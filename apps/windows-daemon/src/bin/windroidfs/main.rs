#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod notify;
mod settings;
mod updates;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tray_icon::menu::{
    CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING,
    MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MSG, MessageBoxW, PostQuitMessage,
    PostThreadMessageW, TranslateMessage, WM_APP,
};
use windows_sys::core::BOOL;
use windroidfs::ipc::transport;
use windroidfs::session::{
    self, DriveChoice, Ended, Event, LinkChoice, Options, Route, Stop, UsbSpeed,
};
use windroidfs::usb_watch::UsbWatch;
use windroidfs::{instance, logging, pairing, wifi};

use settings::Settings;

/// Posted to the UI thread when the status changes to wake its message loop.
const WM_STATUS_CHANGED: u32 = WM_APP + 1;

/// Posted to the UI thread to quit as if Quit had been clicked (see `on_console_event`).
const WM_QUIT_REQUESTED: u32 = WM_APP + 2;

/// The UI thread for `on_console_event`, which Windows calls on a thread of its own.
static UI_THREAD: AtomicU32 = AtomicU32::new(0);

/// Set once shutting down has finished (the phone unmounted) for `on_console_event`.
static SHUT_DOWN: AtomicBool = AtomicBool::new(false);

/// How often to look for a phone anyway, in case a plug-in notification is missed (or Windows refused to send them).
/// Normally `UsbWatch` wakes straight away.
const FALLBACK_POLL: Duration = Duration::from_secs(30);

/// How long to wait before checking the driver service again when it isn't running.
const SERVICE_RETRY: Duration = Duration::from_secs(3);

/// After a link ends, how long the phone may vanish without that counting as an unplug. Leaving Accessory Mode or a driver being put back re-enumerates the phone which can take up to 10 seconds
const SETTLE: Duration = Duration::from_secs(20);

/// How long to wait after tethering ends but USB tethering still on
const TETHER_RETRY: Duration = Duration::from_secs(2);

const ICON_RESOURCE: u16 = 1;
const ICON_CONNECTED: u16 = 2;
const ICON_BUSY: u16 = 3;
const ICON_PROBLEM: u16 = 4;

/// WinFsp's FLOSS exception requires this notice and link in the user interface.
const ABOUT_TEXT: &str = concat!(
    "WinDroidFS ",
    env!("CARGO_PKG_VERSION"),
    "\nMounts your Android phone as a drive over USB.\n\n",
    "Copyright (C) 2026 Wilson Oon\n",
    "Licensed under the GPL-3.0\n\n",
    "Uses WinFsp - Windows File System Proxy,\n",
    "Copyright (C) Bill Zissimopoulos\n",
    "https://github.com/winfsp/winfsp",
);

/// What's happening, as the tray shows it.
#[derive(Clone, Debug, PartialEq)]
enum Status {
    Off,
    /// The privileged driver service isn't running, so no phone can be switched to WinUSB.
    NoService,
    WaitingForPhone,
    Connecting,
    /// Linked over USB, but the phone app isn't answering yet.
    WaitingForApp,
    /// The phone app answered but waits for its owner's fingerprint.
    WaitingForUnlock,
    Mounted {
        drive: char,
        device_name: String,
        webdav: bool,
        usb_speed: UsbSpeed,
        route: Route,
        storage: Vec<(char, String)>,
    },
    /// The last connection ended or failed; waiting for the phone to be unplugged before trying again (see `supervise`).
    Ended(String),
}

impl Status {
    fn describe(&self) -> String {
        match self {
            Status::Off => "Off: phones are left alone".into(),
            Status::NoService => "The WinDroidFS driver service isn't running".into(),
            Status::WaitingForPhone => "Waiting for a phone".into(),
            Status::Connecting => "Connecting to the phone...".into(),
            Status::WaitingForApp => "Open WinDroidFS on your phone to finish connecting".into(),
            Status::WaitingForUnlock => {
                "Unlock WinDroidFS on your phone to finish connecting".into()
            }
            Status::Mounted {
                drive,
                device_name,
                webdav,
                usb_speed,
                route,
                storage,
            } => {
                let name = if device_name.is_empty() {
                    "Phone"
                } else {
                    device_name.as_str()
                };
                let extra: String = storage
                    .iter()
                    .map(|(drive, what)| format!(", {what} at {drive}:"))
                    .collect();
                let via = if *webdav { ", WebDAV" } else { "" };
                let link = match route {
                    Route::DirectUsb => session::speed_name(*usb_speed),
                    other => other.name(),
                };
                format!("{name} is mounted at {drive}: ({link}{via}){extra}")
            }
            Status::Ended(why) => why.clone(),
        }
    }
}

/// State both threads share.
struct Shared {
    settings: Mutex<Settings>,
    status: Mutex<Status>,
    /// Bumped on every status change.
    status_version: AtomicU64,
    /// Stops the connection in progress (if any).
    session_stop: Mutex<Stop>,
    /// Set with a stop that should reconnect straight away (a setting changed), rather than count as the user turning things off.
    restart: AtomicBool,
    /// Set by Reconnect: try again now, even though nothing about the phone changed since the last link ended.
    reconnect: AtomicBool,
    manual: AtomicBool,
    quit: AtomicBool,
    /// Wakes when a USB device comes or goes, or when told to look again.
    watch: UsbWatch,
    /// The slow link speed already notified about, so reconnecting over the same cable doesn't repeat it. Cleared when a fast connection comes along.
    warned_speed: Mutex<Option<UsbSpeed>>,
    ui_thread: u32,
    /// Asks the updates thread to check for a newer PC app (see `updates`).
    update_checks: mpsc::Sender<updates::Check>,
}

impl Shared {
    fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    fn set_status(&self, status: Status) {
        let mut current = lock(&self.status);
        if *current == status {
            return;
        }
        *current = status;
        self.status_version.fetch_add(1, Ordering::SeqCst);
        unsafe { PostThreadMessageW(self.ui_thread, WM_STATUS_CHANGED, 0, 0) };
    }

    /// End the connection in progress. With `restart`, reconnect at once afterwards.
    fn stop_session(&self, restart: bool) {
        if restart {
            self.restart.store(true, Ordering::SeqCst);
        }
        lock(&self.session_stop).request();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn main() {
    logging::init(cfg!(debug_assertions));

    let Some(_instance) = instance::claim() else {
        // Do nothing if already running.
        return;
    };

    let (settings, existed) = Settings::load();
    if !existed {
        // Start with Windows by default. The menu turns it off, and it's never forced back on after that.
        if !cfg!(debug_assertions) {
            autostart::set_enabled(true);
        }
        settings.save();
    }
    logging::set_file_logging(settings.log);
    log::info!(
        "WinDroidFS {} started on {}.",
        env!("CARGO_PKG_VERSION"),
        logging::windows_version()
    );

    if std::env::args().any(|arg| arg == "--installed") {
        std::thread::spawn(|| {
            message_box(
                "WinDroidFS is running in the system tray, by the clock. If you can't see its icon, \
                 it may be under the ^ arrow.\n\nConnect your phone to open its drive, or right-click \
                 the icon for options.",
                "WinDroidFS",
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
            )
        });
    }

    UI_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };

    let (update_checks, checks) = mpsc::channel();
    let shared = Arc::new(Shared {
        settings: Mutex::new(settings),
        status: Mutex::new(Status::WaitingForPhone),
        status_version: AtomicU64::new(1),
        session_stop: Mutex::new(Stop::new()),
        restart: AtomicBool::new(false),
        reconnect: AtomicBool::new(false),
        manual: AtomicBool::new(false),
        quit: AtomicBool::new(false),
        watch: UsbWatch::new(),
        warned_speed: Mutex::new(None),
        ui_thread: unsafe { GetCurrentThreadId() },
        update_checks,
    });
    updates::spawn(shared.clone(), checks);

    let supervisor = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("supervisor".into())
            .spawn(move || supervise(&shared))
            .expect("failed to start the supervisor thread")
    };
    {
        let (shared, quitting) = (shared.clone(), shared.clone());
        wifi::watch(
            move || {
                let settings = shared.settings();
                if settings.enabled
                    && matches!(settings.link, LinkChoice::Auto | LinkChoice::Wifi)
                    && shared.status() == Status::WaitingForPhone
                {
                    shared.watch.wake();
                }
            },
            move || quitting.quit.load(Ordering::SeqCst),
        );
    }

    match Tray::new(&shared) {
        Ok(tray) => tray.run(&shared),
        Err(e) => eprintln!("❌ Couldn't create the tray icon: {e}"),
    }

    shutdown(&shared, supervisor);
    SHUT_DOWN.store(true, Ordering::SeqCst);
}

/// Ctrl+C, Ctrl+Break, or the console window being closed. Unmount first and close.
unsafe extern "system" fn on_console_event(event: u32) -> BOOL {
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            unsafe {
                PostThreadMessageW(UI_THREAD.load(Ordering::SeqCst), WM_QUIT_REQUESTED, 0, 0)
            };
            1
        }
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
            unsafe {
                PostThreadMessageW(UI_THREAD.load(Ordering::SeqCst), WM_QUIT_REQUESTED, 0, 0)
            };

            let deadline = Instant::now() + Duration::from_millis(4500);
            while !SHUT_DOWN.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            1
        }
        _ => 0,
    }
}

/// End the connection (which unmounts) and wait for that to finish before exiting.
fn shutdown(shared: &Shared, supervisor: JoinHandle<()>) {
    shared.quit.store(true, Ordering::SeqCst);
    shared.stop_session(false);
    shared.watch.wake();
    let _ = supervisor.join();
    log::info!("WinDroidFS quit.");
    log::logger().flush();
}

/// Wait for a phone, connect, repeat, until told to quit.
fn supervise(shared: &Shared) {
    let mut held_at: Option<session::Presence> = None;
    let mut ended_at = Instant::now();
    let mut remounting = false;

    while !shared.quit.load(Ordering::SeqCst) {
        let settings = shared.settings();
        if !settings.enabled {
            held_at = None;
            shared.set_status(Status::Off);
            shared.watch.wait(FALLBACK_POLL);
            continue;
        }
        if shared.reconnect.swap(false, Ordering::SeqCst) {
            held_at = None;
        }
        let manual = shared.manual.swap(false, Ordering::SeqCst);

        let presence = session::presence(settings.link);
        // Straight after a link ended, the phone vanishing and reappearing on USB is re-enumeration, not a replug.
        let settling = SETTLE.saturating_sub(ended_at.elapsed());
        if let Some(held) = held_at.as_mut()
            && !settling.is_zero()
        {
            held.adopt_usb(&presence);
        }
        if !presence.any() {
            if held_at.is_some() && !settling.is_zero() {
                shared.watch.wait(settling);
                continue;
            }
            held_at = None;
            shared.set_status(Status::WaitingForPhone);
            if manual {
                notify::show("No phone found", nothing_found_hint(settings.link));
            }
            shared.watch.wait(FALLBACK_POLL);
            continue;
        }
        if held_at.as_ref() == Some(&presence) {
            shared.watch.wait(FALLBACK_POLL);
            continue;
        }
        held_at = None;

        if session::needs_service(settings.link) && !transport::service_available() {
            shared.set_status(Status::NoService);
            shared.watch.wait(SERVICE_RETRY);
            continue;
        }

        let stop = Stop::new();
        *lock(&shared.session_stop) = stop.clone();
        if shared.quit.load(Ordering::SeqCst) || !shared.settings().enabled {
            continue;
        }

        let options = Options {
            force_webdav: settings.use_webdav,
            drive: settings.drive,
            read_only: settings.read_only,
            hide_dotfiles: settings.hide_dotfiles,
            link: settings.link,
        };
        let open_when_mounted = settings.open_on_mount && !remounting;
        let announce_mount = manual || !settings.open_on_mount;
        remounting = false;
        let on_event = |event: Event| match event {
            Event::Connecting => shared.set_status(Status::Connecting),
            Event::RestrictedFolder => notify::show(
                "Android keeps this folder private",
                "Android doesn't let apps, WinDroidFS included, open Android\\data or Android\\obb. adb is allowed in: turn on USB debugging and choose Connect over > ADB only to reach them.",
            ),
            Event::WaitingForApp => shared.set_status(Status::WaitingForApp),
            Event::WaitingForUnlock => shared.set_status(Status::WaitingForUnlock),
            Event::PhoneOutdated {
                device_name,
                version,
                code,
                latest,
                required,
                phone_shows_it,
            } => note_phone_outdated(
                shared,
                &device_name,
                &version,
                code,
                latest,
                required,
                phone_shows_it,
            ),
            Event::StorageMounted { drive, name } => {
                if let Status::Mounted { mut storage, .. } = shared.status() {
                    if announce_mount {
                        notify::show(
                            &format!("The phone's {name} is connected"),
                            &format!("Mounted at {drive}:."),
                        );
                    }
                    storage.push((drive, name));
                    update_storage(shared, storage);
                }
            }
            Event::StorageUnreadable { device_name, name } => {
                warn_unreadable_storage(&device_name, &name)
            }
            Event::StorageUnmounted { drive } => {
                if let Status::Mounted { mut storage, .. } = shared.status() {
                    storage.retain(|(letter, _)| *letter != drive);
                    update_storage(shared, storage);
                }
            }
            Event::PhoneNewer => {
                let _ = shared.update_checks.send(updates::Check::PhoneNewer);
            }
            Event::Mounted {
                drive,
                device_name,
                webdav,
                usb_speed,
                route,
            } => {
                if announce_mount {
                    let name = if device_name.is_empty() {
                        "Your phone"
                    } else {
                        device_name.as_str()
                    };
                    notify::show(
                        &format!("{name} is connected"),
                        &format!("Mounted at {drive}: over {}.", route.name()),
                    );
                }
                shared.set_status(Status::Mounted {
                    drive,
                    device_name,
                    webdav,
                    usb_speed,
                    route,
                    storage: Vec::new(),
                });
                warn_if_slow(shared, usb_speed);
                if open_when_mounted {
                    open_drive(shared);
                }
            }
        };

        let ended = session::run(&options, &stop, &on_event);
        let was = shared.status();
        if matches!(ended, Ended::PhoneLost | Ended::ClosedByPhone)
            && session::presence(settings.link).tethered()
        {
            shared.watch.wait(TETHER_RETRY);
            continue;
        }
        let message = match ended {
            Ended::Stopped => {
                remounting = shared.restart.swap(false, Ordering::SeqCst);
                continue;
            }
            Ended::ClosedByPhone => "The phone disconnected.".to_string(),
            Ended::PhoneLost => "Disconnected.".to_string(),
            Ended::Failed(why) => why,
        };
        held_at = Some(presence);
        ended_at = Instant::now();
        if let Status::Mounted {
            device_name,
            route: Route::Wifi,
            ..
        } = &was
        {
            let name = if device_name.is_empty() {
                "your phone"
            } else {
                device_name.as_str()
            };
            notify::show(
                &format!("Lost the Wi-Fi connection to {name}"),
                "Choose Connect now in the tray menu to try again.",
            );
        } else if manual {
            notify::show("Couldn't connect", &message);
        }
        shared.set_status(Status::Ended(format!(
            "{message} Choose Connect now, or replug the phone, to try again."
        )));
    }
}

/// A menu item for 1 on/off setting
struct Toggle {
    item: CheckMenuItem,
    /// The setting it controls.
    field: fn(&mut Settings) -> &mut bool,
    /// The setting only applies to a new mount, so remount a mounted phone when it changes.
    remount: bool,
    /// Takes effect some other way, right away.
    applied: Option<fn(bool)>,
}

struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    open: MenuItem,
    reconnect: MenuItem,
    shown_icon: u16,
    enabled: CheckMenuItem,
    drives: Vec<(DriveChoice, CheckMenuItem)>,
    links: Vec<(LinkChoice, CheckMenuItem)>,
    toggles: Vec<Toggle>,
    open_log: MenuItem,
    pair: MenuItem,
    forget: MenuItem,
    autostart: CheckMenuItem,
    check_updates: MenuItem,
    about: MenuItem,
    quit: MenuItem,
    /// The status version last shown
    shown_version: u64,
}

impl Tray {
    fn new(shared: &Shared) -> Result<Tray, Box<dyn std::error::Error>> {
        let settings = shared.settings();

        let status = MenuItem::new("", false, None);
        let open = MenuItem::new("Open drive", false, None);
        let reconnect = MenuItem::new("Connect now", false, None);
        let enabled =
            CheckMenuItem::new("Mount phones when plugged in", true, settings.enabled, None);

        let mut drives = vec![(
            DriveChoice::Auto,
            CheckMenuItem::new("Automatic (first free from Z:)", true, false, None),
        )];
        for letter in ('D'..='Z').rev() {
            let item = CheckMenuItem::new(format!("{letter}:"), true, false, None);
            drives.push((DriveChoice::Letter(letter), item));
        }
        let drive_menu = Submenu::new("Drive letter", true);
        for (_, item) in &drives {
            drive_menu.append(item)?;
        }

        let links = [
            (LinkChoice::Auto, "Automatic (USB tethering if it's on)"),
            (LinkChoice::DirectUsb, "Direct USB only"),
            (LinkChoice::Tethering, "USB tethering only"),
            (LinkChoice::Adb, "ADB only (USB debugging)"),
            (LinkChoice::Wifi, "Wi-Fi only (paired phones)"),
        ]
        .map(|(choice, text)| (choice, CheckMenuItem::new(text, true, false, None)))
        .to_vec();
        let link_menu = Submenu::new("Connect over", true);
        for (_, item) in &links {
            link_menu.append(item)?;
        }
        let pair = MenuItem::new("Pair a phone over Wi-Fi...", true, None);
        let forget = MenuItem::new("Forget Wi-Fi phones", true, None);
        link_menu.append_items(&[&PredefinedMenuItem::separator(), &pair, &forget])?;

        let toggle = |text: &str, field: fn(&mut Settings) -> &mut bool, remount: bool| {
            let mut copy = settings.clone();
            let checked = *field(&mut copy);
            Toggle {
                item: CheckMenuItem::new(text, true, checked, None),
                field,
                remount,
                applied: None,
            }
        };
        let toggles = vec![
            // Options
            toggle(
                "Open in Explorer when mounted",
                |s| &mut s.open_on_mount,
                false,
            ),
            toggle("Read-only", |s| &mut s.read_only, true),
            toggle("Hide dot-files", |s| &mut s.hide_dotfiles, true),
            toggle(
                "Check for updates automatically",
                |s| &mut s.check_for_updates,
                false,
            ),
            // Troubleshooting
            toggle("Use WebDAV instead of WinFsp", |s| &mut s.use_webdav, true),
            Toggle {
                applied: Some(logging::set_file_logging),
                ..toggle("Keep a log", |s| &mut s.log, false)
            },
        ];
        let options_menu = Submenu::new("Options", true);
        for toggle in &toggles[..4] {
            options_menu.append(&toggle.item)?;
        }
        let open_log = MenuItem::new("Open log folder", true, None);
        let troubleshooting_menu = Submenu::new("Troubleshooting", true);
        for toggle in &toggles[4..] {
            troubleshooting_menu.append(&toggle.item)?;
        }
        troubleshooting_menu.append(&open_log)?;

        let autostart =
            CheckMenuItem::new("Start with Windows", true, autostart::is_enabled(), None);
        let check_updates = MenuItem::new("Check for updates...", true, None);
        let about = MenuItem::new("About WinDroidFS", true, None);
        let quit = MenuItem::new("Quit WinDroidFS", true, None);

        let menu = Menu::new();
        let items: &[&dyn IsMenuItem] = &[
            &status,
            &open,
            &reconnect,
            &PredefinedMenuItem::separator(),
            &enabled,
            &link_menu,
            &drive_menu,
            &options_menu,
            &troubleshooting_menu,
            &autostart,
            &PredefinedMenuItem::separator(),
            &check_updates,
            &about,
            &quit,
        ];
        menu.append_items(items)?;

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(Icon::from_resource(ICON_RESOURCE, None)?)
            .with_tooltip("WinDroidFS")
            .build()?;

        let mut tray = Tray {
            icon,
            status,
            open,
            reconnect,
            shown_icon: ICON_RESOURCE,
            enabled,
            drives,
            links,
            toggles,
            open_log,
            pair,
            forget,
            autostart,
            check_updates,
            about,
            quit,
            shown_version: 0,
        };
        tray.show_drive_choice(settings.drive);
        tray.show_link_choice(settings.link);
        tray.refresh(shared);
        Ok(tray)
    }

    /// Run the message loop until Quit
    fn run(mut self, shared: &Shared) {
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
            if msg.message == WM_QUIT_REQUESTED {
                unsafe { PostQuitMessage(0) };
                continue;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                self.on_menu(shared, &event);
            }
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                self.on_icon(shared, &event);
            }
            self.refresh(shared);
        }
    }

    fn on_menu(&mut self, shared: &Shared, event: &MenuEvent) {
        let id = event.id();
        if id == self.quit.id() {
            unsafe { PostQuitMessage(0) };
        } else if id == self.open.id() {
            open_drive(shared);
        } else if id == self.reconnect.id() {
            connect_now(shared);
        } else if id == self.pair.id() {
            std::thread::spawn(pair_over_wifi);
        } else if id == self.forget.id() {
            forget_wifi_phones();
        } else if id == self.open_log.id() {
            open_log_folder();
        } else if id == self.check_updates.id() {
            let _ = shared.update_checks.send(updates::Check::Manual);
        } else if id == self.about.id() {
            show_about();
        } else if id == self.enabled.id() {
            let enabled = self.enabled.is_checked();
            self.update_settings(shared, |s| s.enabled = enabled);
            if !enabled {
                shared.stop_session(false);
            }
            shared.watch.wake();
        } else if let Some(toggle) = self.toggles.iter().find(|t| id == t.item.id()) {
            let on = toggle.item.is_checked();
            let (field, remount, applied) = (toggle.field, toggle.remount, toggle.applied);
            self.update_settings(shared, |s| *field(s) = on);
            if let Some(apply) = applied {
                apply(on);
            }
            if remount && matches!(shared.status(), Status::Mounted { .. }) {
                shared.stop_session(true);
            }
        } else if id == self.autostart.id() {
            autostart::set_enabled(self.autostart.is_checked());
            self.autostart.set_checked(autostart::is_enabled());
        } else if let Some(choice) = self
            .drives
            .iter()
            .find(|(_, item)| id == item.id())
            .map(|(choice, _)| *choice)
        {
            self.show_drive_choice(choice);
            let changed = shared.settings().drive != choice;
            self.update_settings(shared, |s| s.drive = choice);
            if changed && matches!(shared.status(), Status::Mounted { .. }) {
                shared.stop_session(true);
            }
        } else if let Some(choice) = self
            .links
            .iter()
            .find(|(_, item)| id == item.id())
            .map(|(choice, _)| *choice)
        {
            self.show_link_choice(choice);
            let changed = shared.settings().link != choice;
            self.update_settings(shared, |s| s.link = choice);
            if changed {
                // Also drops a link still waiting on the old route
                if matches!(
                    shared.status(),
                    Status::Connecting
                        | Status::WaitingForApp
                        | Status::WaitingForUnlock
                        | Status::Mounted { .. }
                ) {
                    shared.stop_session(true);
                }
                shared.watch.wake();
            }
        }
    }

    fn on_icon(&self, shared: &Shared, event: &TrayIconEvent) {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            if can_connect_now(shared) {
                connect_now(shared);
            } else {
                open_drive(shared);
            }
        }
    }

    fn update_settings(&self, shared: &Shared, change: impl FnOnce(&mut Settings)) {
        let mut settings = lock(&shared.settings);
        change(&mut settings);
        settings.save();
    }

    fn show_link_choice(&self, choice: LinkChoice) {
        for (item_choice, item) in &self.links {
            item.set_checked(*item_choice == choice);
        }
    }

    fn show_drive_choice(&self, choice: DriveChoice) {
        for (item_choice, item) in &self.drives {
            item.set_checked(*item_choice == choice);
        }
    }

    /// Bring the menu and tooltip up to date with the status if it has changed.
    fn refresh(&mut self, shared: &Shared) {
        let version = shared.status_version.load(Ordering::SeqCst);
        if version == self.shown_version {
            return;
        }
        self.shown_version = version;

        let status = shared.status();
        let line = status.describe();
        self.status.set_text(line.replace('&', "&&"));
        let tooltip: String = format!("WinDroidFS: {line}").chars().take(127).collect();
        let _ = self.icon.set_tooltip(Some(tooltip));

        match status {
            Status::Mounted { drive, .. } => {
                self.open.set_text(format!("Open {drive}:"));
                self.open.set_enabled(true);
            }
            _ => {
                self.open.set_text("Open drive");
                self.open.set_enabled(false);
            }
        }
        self.reconnect.set_enabled(can_connect_now(shared));
        self.enabled.set_checked(shared.settings().enabled);

        let icon = match status {
            Status::Mounted { .. } => ICON_CONNECTED,
            Status::Connecting | Status::WaitingForApp | Status::WaitingForUnlock => ICON_BUSY,
            Status::NoService | Status::Ended(_) => ICON_PROBLEM,
            Status::Off | Status::WaitingForPhone => ICON_RESOURCE,
        };
        if icon != self.shown_icon
            && let Ok(image) = Icon::from_resource(icon, None)
        {
            let _ = self.icon.set_icon(Some(image));
            self.shown_icon = icon;
        }
    }
}

/// Tell the user once that the cable or port is holding transfers back.
fn warn_if_slow(shared: &Shared, speed: UsbSpeed) {
    let mut warned = lock(&shared.warned_speed);
    let Some(advice) = session::speed_advice(speed) else {
        *warned = None;
        return;
    };
    if *warned == Some(speed) {
        return;
    }
    *warned = Some(speed);
    notify::show(
        &format!("USB Type: {}", session::speed_name(speed)),
        &advice,
    );
}

fn note_phone_outdated(
    shared: &Shared,
    device_name: &str,
    version: &str,
    code: u32,
    latest: &str,
    required: bool,
    phone_shows_it: bool,
) {
    if !required {
        let mut settings = lock(&shared.settings);
        if settings.phone_update_noted == code {
            return;
        }
        settings.phone_update_noted = code;
        settings.save();
        if phone_shows_it {
            return;
        }
    }
    let phone = if device_name.is_empty() {
        "your phone"
    } else {
        device_name
    };
    let why = if required {
        format!("This PC can't connect to it until it's updated to {latest}.")
    } else {
        format!(
            "It has {version}; {latest} is out, with fixes and improvements. It still works meanwhile."
        )
    };
    let text = format!(
        "Update the WinDroidFS app on {phone}.\n\n{why}\n\nUpdate it where you installed it from: F-Droid, IzzyOnDroid \
         or the GitHub releases page."
    );
    std::thread::spawn(move || {
        message_box(
            &text,
            "WinDroidFS",
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        )
    });
}

fn warn_unreadable_storage(device_name: &str, name: &str) {
    let phone = if device_name.is_empty() {
        "Your phone"
    } else {
        device_name
    };
    let text = format!(
        "{phone} found {name}, but Android can't read it, so WinDroidFS can't show it.\n\n\
         Android reads only FAT32 and exFAT storage. Partitions in other formats, such as NTFS, \
         or damaged ones, stay hidden. Linux partitions (ext4) aren't reported by Android at all.\n\n\
         To open it, put it in this PC directly instead."
    );
    std::thread::spawn(move || {
        message_box(
            &text,
            "WinDroidFS",
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST,
        )
    });
}

fn message_box(text: &str, caption: &str, style: u32) -> i32 {
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, caption) = (wide(text), wide(caption));
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), style) }
}

/// On its own thread: finding the phone takes seconds, and the code waits for the user.
fn pair_over_wifi() {
    let result = wifi::identity().map_err(|e| e.to_string()).and_then(|identity| {
        pairing::pair_by_code(&identity, &|name, code| {
            let text = format!(
                "{name} wants to pair over Wi-Fi.\n\nYour phone should show this code:\n\n        {code}\n\nDoes it?"
            );
            message_box(&text, "Pair a phone", MB_YESNO | MB_ICONQUESTION) == IDYES
        })
    });
    match result {
        Ok(phone) => notify::show(
            &format!("Paired with {}", phone.name),
            "It can connect over Wi-Fi from now on, while the app is open on it.",
        ),
        Err(why) => notify::show("Not paired", &why),
    }
}

fn forget_wifi_phones() {
    let text = "Forget every phone paired for Wi-Fi? Each will need pairing again, over USB or with a code.";
    if message_box(text, "Forget Wi-Fi phones", MB_YESNO | MB_ICONQUESTION) == IDYES {
        match wifi::forget_all() {
            Ok(()) => notify::show("Forgot Wi-Fi phones", "Pair again to connect over Wi-Fi."),
            Err(e) => notify::show("Couldn't forget Wi-Fi phones", &e.to_string()),
        }
    }
}

fn show_about() {
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, caption) = (wide(ABOUT_TEXT), wide("About WinDroidFS"));
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        )
    };
}

/// Open the folder holding the log file in Explorer.
fn open_log_folder() {
    let Some(dir) = logging::log_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}

fn can_connect_now(shared: &Shared) -> bool {
    shared.settings().enabled
        && matches!(
            shared.status(),
            Status::WaitingForPhone | Status::Ended(_) | Status::NoService
        )
}

fn connect_now(shared: &Shared) {
    shared.manual.store(true, Ordering::SeqCst);
    shared.reconnect.store(true, Ordering::SeqCst);
    shared.set_status(Status::Connecting);
    shared.watch.wake();
}

fn nothing_found_hint(link: LinkChoice) -> &'static str {
    match link {
        LinkChoice::Wifi => {
            "Open WinDroidFS on a paired phone on the same Wi-Fi, then choose Connect now again."
        }
        LinkChoice::Adb => "Plug the phone in with USB debugging on, then try again.",
        LinkChoice::Tethering => "Plug the phone in and turn on USB tethering, then try again.",
        LinkChoice::DirectUsb => "Plug the phone in with a USB cable, then try again.",
        LinkChoice::Auto => {
            "Plug the phone in, or open WinDroidFS on a phone paired for Wi-Fi, then try again."
        }
    }
}

fn update_storage(shared: &Shared, storage: Vec<(char, String)>) {
    if let Status::Mounted {
        drive,
        device_name,
        webdav,
        usb_speed,
        route,
        ..
    } = shared.status()
    {
        shared.set_status(Status::Mounted {
            drive,
            device_name,
            webdav,
            usb_speed,
            route,
            storage,
        });
    }
}

/// Open the mounted drive in Explorer if there is one.
fn open_drive(shared: &Shared) {
    if let Status::Mounted { drive, .. } = shared.status() {
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("{drive}:\\"))
            .spawn();
    }
}
