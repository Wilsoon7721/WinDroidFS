use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::frame::{self, Frame};
use crate::socket::Guarded;
use prost::Message;
use rusb::{Context, DeviceHandle};

use crate::windroid::packet::Payload;
use crate::windroid::{
    CreateRequest, DeleteRequest, DirectoryRequest, ErrorCode, FileInfo, FileReadRequest,
    FlushRequest, Goodbye, OperationResponse, Packet, PairRequest, PairResponse, Ping, Pong,
    RenameRequest, SetTimesRequest, StatRequest, StorageVolume, StorageVolumesRequest,
    TruncateRequest, UpdateNotice, UsbSpeed, VolumeInfoRequest, WriteRequest,
};

/// How long to wait for the phone to answer a request
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const NETWORK_REPLY_TIMEOUT: Duration = Duration::from_secs(45);
const NETWORK_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);
const SLOW_REQUEST: Duration = Duration::from_secs(5);
const SYNC_TIMEOUT: Duration = Duration::from_secs(120);

/// After this long with no requests, the link thread pings the phone to check it's still there
const HEARTBEAT_AFTER: Duration = Duration::from_secs(3);

/// How long a health-check ping may take. A ping is answered straight away by a phone that's alive, so this can be much shorter than [`REPLY_TIMEOUT`]
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);

/// Size of each USB read. Must be a multiple of the max packet size (512, or 1024 on USB 3) or a full packet can overflow it. Frames longer than this simply take several reads.
const READ_CHUNK: usize = 64 * 1024;

/// The most file data asked for in one request. The phone allocates a buffer this size, and it keeps every frame far below `frame::MAX_PAYLOAD`. Larger reads are split into several.
pub const MAX_READ: u32 = 1024 * 1024;

/// The most file data sent in one write request. Larger writes are split.
pub const MAX_WRITE: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub enum PhoneError {
    /// Phone was unplugged or the link failed
    Disconnected,
    /// The phone hung up (its Disconnect button) by answering with a goodbye
    ClosedByPhone,
    /// Request couldn't be delivered or answered (timeout, USB error)
    Transport(String),
    /// Phone answered, and the answer was no
    Remote { code: ErrorCode, message: String },
    /// Phone answered with a message of the wrong type
    UnexpectedReply,
}

impl std::fmt::Display for PhoneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PhoneError::Disconnected => write!(f, "the phone is disconnected"),
            PhoneError::Transport(why) => write!(f, "{why}"),
            PhoneError::Remote { code, message } => write!(f, "{message} ({code:?})"),
            PhoneError::UnexpectedReply => write!(f, "the phone sent an unexpected reply"),
            PhoneError::ClosedByPhone => write!(f, "the phone ended the connection"),
        }
    }
}

/// One chunk of file data.
pub struct ReadChunk {
    pub data: Vec<u8>,
    pub eof: bool,
}

pub struct VolumeInfo {
    pub total_bytes: u64,
    pub free_bytes: u64,
}

struct UsbJob {
    payload: Payload,
    volume: Arc<str>,
    // How long to wait for the phone to reply
    timeout: Duration,
    reply: mpsc::SyncSender<Result<Payload, PhoneError>>,
}

#[derive(Clone, Debug)]
pub struct PhoneClient {
    tx: mpsc::Sender<UsbJob>,
    speed: UsbSpeed,
    reply_timeout: Duration,
    alive: Arc<AtomicBool>,
    closed_by_phone: Arc<AtomicBool>,
    volume: Arc<str>,
}

impl PhoneClient {
    /// Take ownership of the opened accessory and start the link thread
    /// The thread runs until every clone of the returned client has been dropped, then releases the interface
    pub fn start(handle: DeviceHandle<Context>, interface: u8, out_ep: u8, in_ep: u8) -> Self {
        let speed = usb_speed(handle.device().speed());
        let usb = Usb {
            handle,
            interface,
            out_ep,
            in_ep,
        };
        Self::spawn(Box::new(usb), speed, false)
    }

    /// The same, over a socket to the phone (USB tethering). The link speed isn't known.
    pub fn over_tcp(stream: TcpStream) -> io::Result<Self> {
        // Each request waits for its reply, so don't let Nagle hold them back.
        stream.set_nodelay(true)?;
        Ok(Self::spawn(
            Box::new(Tcp(Guarded::new(stream))),
            UsbSpeed::Unknown,
            true,
        ))
    }

    /// The same, over Wi-Fi with the TLS handshake already done (see `wifi::connect`).
    pub fn over_tls(stream: crate::wifi::TlsStream) -> Self {
        Self::spawn(Box::new(Tls(stream)), UsbSpeed::Unknown, true)
    }

    fn spawn(transport: Box<dyn Transport>, speed: UsbSpeed, network: bool) -> Self {
        let (tx, rx) = mpsc::channel::<UsbJob>();
        let alive = Arc::new(AtomicBool::new(true));
        let (reply_timeout, heartbeat_timeout) = if network {
            (NETWORK_REPLY_TIMEOUT, NETWORK_HEARTBEAT_TIMEOUT)
        } else {
            (REPLY_TIMEOUT, HEARTBEAT_TIMEOUT)
        };
        let link = Link {
            speed,
            heartbeat_timeout,
            transport,
            inbox: Vec::new(),
            scratch: vec![0u8; READ_CHUNK],
            next_id: 0,
        };
        let closed_by_phone = Arc::new(AtomicBool::new(false));
        let (thread_alive, thread_closed) = (alive.clone(), closed_by_phone.clone());
        thread::Builder::new()
            .name("windroid-link".into())
            .spawn(move || link_thread(link, rx, &thread_alive, &thread_closed))
            .expect("failed to start the link thread");
        PhoneClient {
            tx,
            speed,
            reply_timeout,
            alive,
            closed_by_phone,
            volume: Arc::from(""),
        }
    }

    pub fn on_volume(&self, id: &str) -> PhoneClient {
        PhoneClient {
            volume: Arc::from(id),
            ..self.clone()
        }
    }

    pub fn volume_id(&self) -> &str {
        &self.volume
    }

    // Tell the phone this PC is disconnecting so it ends the link
    pub fn goodbye(&self) {
        let _ = self.call_within(Payload::Goodbye(Goodbye {}), Duration::from_secs(1));
    }

    /// The speed the USB link was negotiated at, which caps how fast transfers can go
    pub fn usb_speed(&self) -> UsbSpeed {
        self.speed
    }

    /// False once the link has died. Will never become true again - reconnecting means a new handshake and client
    pub fn is_connected(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// The link ended because the phone hung up, so reconnecting by itself would go against the user.
    pub fn closed_by_phone(&self) -> bool {
        self.closed_by_phone.load(Ordering::SeqCst)
    }

    /// Send one request and wait for its reply
    fn call(&self, payload: Payload) -> Result<Payload, PhoneError> {
        self.call_within(payload, self.reply_timeout)
    }

    /// One request and its reply, for exchanges with no method of their own (pairing by code).
    pub(crate) fn request(
        &self,
        payload: Payload,
        timeout: Duration,
    ) -> Result<Payload, PhoneError> {
        self.call_within(payload, timeout)
    }

    /// [`PhoneClient::call`], waiting at most `timeout` for the reply
    fn call_within(&self, payload: Payload, timeout: Duration) -> Result<Payload, PhoneError> {
        if !self.is_connected() {
            return Err(PhoneError::Disconnected);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(UsbJob {
                payload,
                volume: self.volume.clone(),
                timeout,
                reply: reply_tx,
            })
            .map_err(|_| PhoneError::Disconnected)?;
        reply_rx.recv().map_err(|_| PhoneError::Disconnected)?
    }

    /// Check the phone is answering. Returns its name ("Wilson's S25+"), which is empty if the phone app predates sending it.
    /// Gives up after a few seconds: a phone app that's listening answers a ping near instantly.
    pub fn ping(&self) -> Result<String, PhoneError> {
        self.pong().map(|pong| pong.device_name)
    }

    /// The whole answer to a ping: also whether the phone is locked, and whether it shares only some folders.
    pub fn pong(&self) -> Result<Pong, PhoneError> {
        match self.call_within(Payload::Ping(ping(self.speed)), HEARTBEAT_TIMEOUT)? {
            Payload::Pong(pong) => Ok(pong),
            _ => Err(PhoneError::UnexpectedReply),
        }
    }

    /// Entries of the directory at `path` (Separated by `/`, `/` is the root)
    pub fn list_dir(&self, path: &str) -> Result<Vec<FileInfo>, PhoneError> {
        let reply = self.call(Payload::DirRequest(DirectoryRequest {
            path: path.to_string(),
        }))?;
        let Payload::DirResponse(resp) = reply else {
            return Err(PhoneError::UnexpectedReply);
        };
        if !resp.success {
            return Err(remote_error(resp.error_code(), resp.error_message));
        }
        Ok(resp.files)
    }

    /// Metadata for one path
    pub fn stat(&self, path: &str) -> Result<FileInfo, PhoneError> {
        let reply = self.call(Payload::StatRequest(StatRequest {
            path: path.to_string(),
        }))?;
        let Payload::StatResponse(resp) = reply else {
            return Err(PhoneError::UnexpectedReply);
        };
        if !resp.success {
            return Err(remote_error(resp.error_code(), resp.error_message));
        }
        resp.info.ok_or(PhoneError::UnexpectedReply)
    }

    /// Up to `len` bytes of the file at `path`, starting at `offset`. `len` is clamped to [`MAX_READ`], callers wanting more should loop.
    pub fn read(&self, path: &str, offset: u64, len: u32) -> Result<ReadChunk, PhoneError> {
        let reply = self.call(Payload::FileReq(FileReadRequest {
            path: path.to_string(),
            offset: offset as i64,
            max_bytes: len.min(MAX_READ) as i32,
        }))?;
        let Payload::FileRes(resp) = reply else {
            return Err(PhoneError::UnexpectedReply);
        };
        if !resp.success {
            return Err(remote_error(resp.error_code(), resp.error_message));
        }
        Ok(ReadChunk {
            data: resp.data,
            eof: resp.eof,
        })
    }

    pub fn volume_info(&self) -> Result<VolumeInfo, PhoneError> {
        let reply = self.call(Payload::VolumeRequest(VolumeInfoRequest {}))?;
        let Payload::VolumeResponse(resp) = reply else {
            return Err(PhoneError::UnexpectedReply);
        };
        Ok(VolumeInfo {
            total_bytes: resp.total_bytes.max(0) as u64,
            free_bytes: resp.free_bytes.max(0) as u64,
        })
    }

    pub fn storage_volumes(&self) -> Result<Vec<StorageVolume>, PhoneError> {
        match self.call(Payload::StorageRequest(StorageVolumesRequest {}))? {
            Payload::StorageResponse(resp) => Ok(resp.volumes),
            _ => Ok(Vec::new()),
        }
    }

    /// Send a write-type request and unwrap its `OperationResponse`
    fn operation(&self, payload: Payload) -> Result<OperationResponse, PhoneError> {
        self.operation_within(payload, self.reply_timeout)
    }

    fn operation_within(
        &self,
        payload: Payload,
        timeout: Duration,
    ) -> Result<OperationResponse, PhoneError> {
        let Payload::OpResponse(resp) = self.call_within(payload, timeout)? else {
            return Err(PhoneError::UnexpectedReply);
        };
        if !resp.success {
            return Err(remote_error(resp.error_code(), resp.error_message));
        }
        Ok(resp)
    }

    /// Create an empty file or a folder and return its metadata
    pub fn create(&self, path: &str, is_directory: bool) -> Result<FileInfo, PhoneError> {
        let resp = self.operation(Payload::CreateRequest(CreateRequest {
            path: path.to_string(),
            is_directory,
        }))?;
        resp.info.ok_or(PhoneError::UnexpectedReply)
    }

    /// Write `data` at `offset` - returns the bytes written and the file's metadata afterwards. `data` must be at most [`MAX_WRITE`] bytes, callers with more should loop.
    pub fn write(
        &self,
        path: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<(u64, FileInfo), PhoneError> {
        debug_assert!(data.len() <= MAX_WRITE, "write larger than MAX_WRITE");
        let resp = self.operation(Payload::WriteRequest(WriteRequest {
            path: path.to_string(),
            offset: offset as i64,
            data: data.to_vec(),
        }))?;
        let info = resp.info.ok_or(PhoneError::UnexpectedReply)?;
        Ok((resp.bytes_written.max(0) as u64, info))
    }

    /// Set a file's length and return its metadata afterwards
    pub fn truncate(&self, path: &str, size: u64) -> Result<FileInfo, PhoneError> {
        let resp = self.operation(Payload::TruncateRequest(TruncateRequest {
            path: path.to_string(),
            size: size as i64,
        }))?;
        resp.info.ok_or(PhoneError::UnexpectedReply)
    }

    /// Delete a file or an empty folder
    pub fn delete(&self, path: &str) -> Result<(), PhoneError> {
        self.operation_within(
            Payload::DeleteRequest(DeleteRequest {
                path: path.to_string(),
            }),
            SYNC_TIMEOUT,
        )
        .map(|_| ())
    }

    pub fn rename(&self, from: &str, to: &str, replace_existing: bool) -> Result<(), PhoneError> {
        self.operation_within(
            Payload::RenameRequest(RenameRequest {
                from_path: from.to_string(),
                to_path: to.to_string(),
                replace_existing,
            }),
            SYNC_TIMEOUT,
        )
        .map(|_| ())
    }

    /// Set the modification time. May not always reflect due to Android file system behaviour.
    pub fn set_modified(&self, path: &str, modified_ms: i64) -> Result<(), PhoneError> {
        self.operation(Payload::SetTimesRequest(SetTimesRequest {
            path: path.to_string(),
            last_modified_ms: modified_ms,
        }))
        .map(|_| ())
    }

    /// Swap Wi-Fi certificates with the phone. It only agrees over a USB link.
    pub fn pair(&self, certificate: &[u8]) -> Result<PairResponse, PhoneError> {
        let reply = self.call(Payload::PairRequest(PairRequest {
            certificate: certificate.to_vec(),
            host_name: std::env::var("COMPUTERNAME").unwrap_or_default(),
        }))?;
        let Payload::PairResponse(resp) = reply else {
            return Err(PhoneError::UnexpectedReply);
        };
        if !resp.success {
            return Err(remote_error(ErrorCode::AccessDenied, resp.error_message));
        }
        Ok(resp)
    }

    /// Tell the phone its app needs updating, so it shows its "Outdated version" screen. Phone apps that predate this
    /// answer with an empty reply, which is fine: they can't show the screen, and the PC says so instead.
    pub fn update_notice(&self, required: bool, latest_version: &str) -> Result<(), PhoneError> {
        self.operation(Payload::UpdateNotice(UpdateNotice {
            required,
            latest_version: latest_version.to_string(),
        }))
        .map(|_| ())
    }

    /// Have the phone close and sync a file it has been writing.
    pub fn flush(&self, path: &str) -> Result<(), PhoneError> {
        self.operation_within(
            Payload::FlushRequest(FlushRequest {
                path: path.to_string(),
            }),
            SYNC_TIMEOUT,
        )
        .map(|_| ())
    }
}

/// A failed response. An `OK` code alongside `success = false` would mean a phone that didn't fill the code in, raises `IoError` in this case.
fn remote_error(code: ErrorCode, message: String) -> PhoneError {
    let code = if code == ErrorCode::Ok {
        ErrorCode::IoError
    } else {
        code
    };
    PhoneError::Remote { code, message }
}

fn usb_speed(speed: rusb::Speed) -> UsbSpeed {
    match speed {
        rusb::Speed::Low => UsbSpeed::Low,
        rusb::Speed::Full => UsbSpeed::Full,
        rusb::Speed::High => UsbSpeed::High,
        rusb::Speed::Super => UsbSpeed::Super,
        rusb::Speed::SuperPlus => UsbSpeed::SuperPlus,
        _ => UsbSpeed::Unknown,
    }
}

/// The ping sent to the phone, carrying this PC's name and the link speed for the phone's dashboard. The phone has no way to find out the speed itself.
fn ping(speed: UsbSpeed) -> Ping {
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Ping {
        timestamp_ms,
        host_name: std::env::var("COMPUTERNAME").unwrap_or_default(),
        usb_speed: speed as i32,
    }
}

/// The pipe the frames travel through: the accessory's bulk endpoints, or a socket.
trait Transport: Send {
    fn send(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), PhoneError>;
    /// Whatever arrives within `timeout`. 0 means nothing has yet.
    fn receive(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, PhoneError>;
    fn close(&mut self);
}

struct Usb {
    handle: DeviceHandle<Context>,
    interface: u8,
    out_ep: u8,
    in_ep: u8,
}

impl Transport for Usb {
    fn send(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), PhoneError> {
        self.handle
            .write_bulk(self.out_ep, bytes, timeout)
            .map(|_| ())
            .map_err(usb_error)
    }

    fn receive(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, PhoneError> {
        match self.handle.read_bulk(self.in_ep, buf, timeout) {
            Ok(n) => Ok(n),
            Err(rusb::Error::Timeout) => Ok(0),
            Err(e) => Err(usb_error(e)),
        }
    }

    fn close(&mut self) {
        let _ = self.handle.release_interface(self.interface);
    }
}

struct Tls(crate::wifi::TlsStream);

impl Transport for Tls {
    fn send(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), PhoneError> {
        self.0
            .sock
            .get_ref()
            .set_write_timeout(Some(timeout))
            .map_err(tcp_error)?;
        self.0.write_all(bytes).map_err(tcp_error)?;
        self.0.flush().map_err(tcp_error)
    }

    fn receive(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, PhoneError> {
        let timeout = timeout.max(Duration::from_millis(1));
        self.0
            .sock
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(tcp_error)?;
        // A timeout mid-record is fine: rustls keeps what it has and carries on next time.
        match self.0.read(buf) {
            Ok(0) => Err(PhoneError::Disconnected),
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(tcp_error(e)),
        }
    }

    fn close(&mut self) {
        self.0.conn.send_close_notify();
        let _ = self.0.flush();
        let _ = self.0.sock.get_ref().shutdown(Shutdown::Both);
    }
}

struct Tcp(Guarded);

impl Transport for Tcp {
    fn send(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), PhoneError> {
        self.0
            .get_ref()
            .set_write_timeout(Some(timeout))
            .map_err(tcp_error)?;
        self.0.write_all(bytes).map_err(tcp_error)
    }

    fn receive(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, PhoneError> {
        // A zero timeout means "wait forever" to a socket.
        let timeout = timeout.max(Duration::from_millis(1));
        self.0
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(tcp_error)?;
        match self.0.read(buf) {
            Ok(0) => Err(PhoneError::Disconnected),
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(tcp_error(e)),
        }
    }

    fn close(&mut self) {
        let _ = self.0.get_ref().shutdown(Shutdown::Both);
    }
}

/// The open link plus the state that has to survive between requests
struct Link {
    speed: UsbSpeed,
    heartbeat_timeout: Duration,
    transport: Box<dyn Transport>,
    /// Bytes read from the phone that don't yet make up a whole frame. Kept across requests.
    inbox: Vec<u8>,
    scratch: Vec<u8>,
    next_id: u32,
}

fn link_thread(
    mut link: Link,
    rx: mpsc::Receiver<UsbJob>,
    alive: &AtomicBool,
    closed_by_phone: &AtomicBool,
) {
    let mut established = false;

    loop {
        let job = match rx.recv_timeout(HEARTBEAT_AFTER) {
            Ok(job) => job,
            // Been quiet for a while. Make sure the phone is still there.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !established || link.healthy() {
                    continue;
                }
                break;
            }

            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let what = describe(&job.payload);
        let started = Instant::now();
        let result = link.exchange(job.payload, &job.volume, job.timeout);
        established |= result.is_ok();
        let link_failed = match &result {
            Err(PhoneError::Disconnected) => true,
            Err(PhoneError::ClosedByPhone) => {
                closed_by_phone.store(true, Ordering::SeqCst);
                true
            }
            Err(PhoneError::Transport(_)) => established && !link.healthy(),
            _ => false,
        };

        let took = started.elapsed();
        match &result {
            Err(PhoneError::Remote { .. }) => {}
            Err(e) => {
                // Which request the phone was stuck on, when it stops answering, is the only clue to why.
                let verdict = if link_failed {
                    "giving up on the link"
                } else {
                    "the link is still up"
                };
                log::warn!(
                    "⚠️  {what} failed after {:.1}s: {e}; {verdict}.",
                    took.as_secs_f32()
                );
            }
            Ok(_) if took >= SLOW_REQUEST => {
                log::info!("🐢 The phone took {:.1}s for a {what}.", took.as_secs_f32());
            }
            Ok(_) => {}
        }
        let _ = job.reply.send(result);
        if link_failed {
            break;
        }
    }

    // From here on every request fails at once (see `PhoneClient::call`). Queued jobs will also fail.
    alive.store(false, Ordering::SeqCst);
    link.transport.close();
}

/// A request in a few words for the log, e.g. "write of 1048576 bytes at 3145728 to /x/big1.bin". Never the data.
fn describe(payload: &Payload) -> String {
    match payload {
        Payload::Ping(_) => "ping".into(),
        Payload::DirRequest(r) => format!("listing {}", r.path),
        Payload::StatRequest(r) => format!("stat of {}", r.path),
        Payload::FileReq(r) => format!(
            "read of {} bytes at {} from {}",
            r.max_bytes, r.offset, r.path
        ),
        Payload::WriteRequest(r) => {
            format!(
                "write of {} bytes at {} to {}",
                r.data.len(),
                r.offset,
                r.path
            )
        }
        Payload::CreateRequest(r) => format!("create of {}", r.path),
        Payload::TruncateRequest(r) => format!("resize of {} to {} bytes", r.path, r.size),
        Payload::DeleteRequest(r) => format!("delete of {}", r.path),
        Payload::RenameRequest(r) => format!("rename of {} to {}", r.from_path, r.to_path),
        Payload::SetTimesRequest(r) => format!("timestamp of {}", r.path),
        Payload::FlushRequest(r) => format!("sync of {}", r.path),
        Payload::VolumeRequest(_) => "free-space check".into(),
        Payload::StorageRequest(_) => "storage list".into(),
        Payload::Goodbye(_) => "goodbye".into(),
        Payload::UpdateNotice(_) => "update notice".into(),
        _ => "request".into(),
    }
}

impl Link {
    fn healthy(&mut self) -> bool {
        matches!(
            self.exchange(Payload::Ping(ping(self.speed)), "", self.heartbeat_timeout),
            Ok(Payload::Pong(_))
        )
    }

    /// Send one request and wait up to `timeout` for the reply carrying its `request_id`
    fn exchange(
        &mut self,
        payload: Payload,
        volume: &str,
        timeout: Duration,
    ) -> Result<Payload, PhoneError> {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let request = Packet {
            request_id: self.next_id,
            payload: Some(payload),
            volume_id: volume.to_string(),
        };
        exchange(
            self.transport.as_mut(),
            &request,
            &mut self.inbox,
            &mut self.scratch,
            timeout,
        )
    }
}

/// Send `request` and wait up to `timeout` for the reply carrying the same `request_id`
fn exchange(
    transport: &mut dyn Transport,
    request: &Packet,
    inbox: &mut Vec<u8>,
    scratch: &mut [u8],
    timeout: Duration,
) -> Result<Payload, PhoneError> {
    let framed = frame::encode(&request.encode_to_vec());
    transport.send(&framed, timeout)?;

    let deadline = Instant::now() + timeout;
    loop {
        loop {
            match frame::take_frame(inbox) {
                Frame::Complete(bytes) => match Packet::decode(bytes.as_slice()) {
                    Ok(reply) if reply.request_id == request.request_id => {
                        let said_goodbye = matches!(request.payload, Some(Payload::Goodbye(_)));
                        return match reply.payload {
                            Some(Payload::Goodbye(_)) if !said_goodbye => {
                                Err(PhoneError::ClosedByPhone)
                            }
                            payload => payload.ok_or(PhoneError::UnexpectedReply),
                        };
                    }
                    Ok(stale) => log::warn!(
                        "⚠️  Dropped a late reply to request {} (waiting for {}).",
                        stale.request_id,
                        request.request_id
                    ),
                    Err(e) => log::warn!("⚠️  Dropped an unreadable message from the phone: {e}"),
                },
                Frame::Skipped(n) => {
                    log::warn!("⚠️  Skipped {n} corrupt bytes on the link while resyncing.")
                }
                Frame::Incomplete => break,
            }
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(PhoneError::Transport(format!(
                "the phone didn't answer request {} within {}s",
                request.request_id,
                timeout.as_secs()
            )));
        }

        let n = transport.receive(scratch, deadline - now)?;
        inbox.extend_from_slice(&scratch[..n]);
    }
}

fn usb_error(e: rusb::Error) -> PhoneError {
    match e {
        rusb::Error::NoDevice | rusb::Error::NotFound | rusb::Error::Io => PhoneError::Disconnected,
        other => PhoneError::Transport(format!("USB error: {other}")),
    }
}

fn tcp_error(e: io::Error) -> PhoneError {
    match e.kind() {
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::NotConnected => PhoneError::Disconnected,
        _ => PhoneError::Transport(format!("network error: {e}")),
    }
}

#[cfg(test)]
impl PhoneClient {
    /// A client answered from a local folder instead of a phone, mirroring the phone's FileServer.kt. Lets the filesystem layers be tested for real without a device.
    pub fn local(root: std::path::PathBuf) -> Self {
        Self::local_with_volumes(root, Vec::new())
    }

    pub fn local_with_volumes(
        root: std::path::PathBuf,
        volumes: Vec<(StorageVolume, std::path::PathBuf)>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<UsbJob>();
        thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                let reply = match job.payload {
                    Payload::StorageRequest(_) => {
                        Payload::StorageResponse(crate::windroid::StorageVolumesResponse {
                            volumes: volumes.iter().map(|(v, _)| v.clone()).collect(),
                        })
                    }
                    payload => {
                        let root = volumes
                            .iter()
                            .find(|(v, _)| *v.id == *job.volume)
                            .map_or(&root, |(_, dir)| dir);
                        local::answer(root, payload)
                    }
                };
                let _ = job.reply.send(Ok(reply));
            }
        });
        PhoneClient {
            tx,
            speed: UsbSpeed::Unknown,
            reply_timeout: REPLY_TIMEOUT,
            alive: Arc::new(AtomicBool::new(true)),
            closed_by_phone: Arc::new(AtomicBool::new(false)),
            volume: Arc::from(""),
        }
    }
}

#[cfg(test)]
mod local {
    use std::fs;
    use std::io::{Read, Seek, SeekFrom};
    use std::path::{Path, PathBuf};
    use std::time::UNIX_EPOCH;

    use super::{MAX_READ, Payload};
    use crate::windroid::{
        DirectoryResponse, ErrorCode, FileInfo, FileReadResponse, OperationResponse, Pong,
        StatResponse, VolumeInfoResponse,
    };

    pub fn answer(root: &Path, request: Payload) -> Payload {
        match request {
            Payload::Ping(p) => Payload::Pong(Pong {
                timestamp_ms: p.timestamp_ms,
                device_name: "Test Phone".into(),
                ..Default::default()
            }),
            Payload::DirRequest(r) => Payload::DirResponse(list(root, &resolve(root, &r.path))),
            Payload::StatRequest(r) => Payload::StatResponse(stat(root, &resolve(root, &r.path))),
            Payload::FileReq(r) => {
                Payload::FileRes(read(&resolve(root, &r.path), r.offset, r.max_bytes))
            }
            Payload::VolumeRequest(_) => Payload::VolumeResponse(VolumeInfoResponse {
                total_bytes: 64 * 1024 * 1024 * 1024,
                free_bytes: 16 * 1024 * 1024 * 1024,
            }),
            Payload::CreateRequest(r) => op(create(&resolve(root, &r.path), r.is_directory)),
            Payload::WriteRequest(r) => op(write(&resolve(root, &r.path), r.offset, &r.data)),
            Payload::TruncateRequest(r) => op(truncate(&resolve(root, &r.path), r.size)),
            Payload::DeleteRequest(r) => op(delete(&resolve(root, &r.path))),
            Payload::RenameRequest(r) => op(rename(
                &resolve(root, &r.from_path),
                &resolve(root, &r.to_path),
                r.replace_existing,
            )),
            // Best effort on the phone, so always fine here too.
            Payload::SetTimesRequest(_) | Payload::FlushRequest(_) => op(Ok((None, 0))),
            other => panic!("the local phone doesn't answer {other:?}"),
        }
    }

    type OpResult = Result<(Option<FileInfo>, i64), ErrorCode>;

    fn op(result: OpResult) -> Payload {
        Payload::OpResponse(match result {
            Ok((info, bytes_written)) => OperationResponse {
                success: true,
                info,
                bytes_written,
                ..Default::default()
            },
            Err(code) => OperationResponse {
                success: false,
                error_code: code as i32,
                ..Default::default()
            },
        })
    }

    fn info_of(path: &Path) -> Option<FileInfo> {
        fs::metadata(path).ok().map(|m| info(path, &m))
    }

    fn create(path: &Path, is_directory: bool) -> OpResult {
        if path.exists() {
            return Err(ErrorCode::AlreadyExists);
        }
        if !path.parent().is_some_and(Path::is_dir) {
            return Err(ErrorCode::NotFound);
        }
        let made = if is_directory {
            fs::create_dir(path)
        } else {
            fs::File::create_new(path).map(|_| ())
        };
        made.map_err(|_| ErrorCode::IoError)?;
        Ok((info_of(path), 0))
    }

    fn write(path: &Path, offset: i64, data: &[u8]) -> OpResult {
        use std::io::Write;
        if offset < 0 {
            return Err(ErrorCode::InvalidRequest);
        }
        if path.is_dir() {
            return Err(ErrorCode::IsADirectory);
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|_| ErrorCode::NotFound)?;
        file.seek(SeekFrom::Start(offset as u64))
            .and_then(|_| file.write_all(data))
            .map_err(|_| ErrorCode::IoError)?;
        drop(file);
        Ok((info_of(path), data.len() as i64))
    }

    fn truncate(path: &Path, size: i64) -> OpResult {
        if size < 0 {
            return Err(ErrorCode::InvalidRequest);
        }
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|_| ErrorCode::NotFound)?;
        file.set_len(size as u64).map_err(|_| ErrorCode::IoError)?;
        drop(file);
        Ok((info_of(path), 0))
    }

    fn delete(path: &Path) -> OpResult {
        let meta = fs::metadata(path).map_err(|_| ErrorCode::NotFound)?;
        if meta.is_dir() {
            if fs::read_dir(path)
                .map_err(|_| ErrorCode::IoError)?
                .next()
                .is_some()
            {
                return Err(ErrorCode::DirectoryNotEmpty);
            }
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
        .map_err(|_| ErrorCode::IoError)?;
        Ok((None, 0))
    }

    fn rename(from: &Path, to: &Path, replace_existing: bool) -> OpResult {
        if !from.exists() {
            return Err(ErrorCode::NotFound);
        }
        // Renaming only the case of a name ("photo.jpg" -> "Photo.jpg") is the same file on a case-insensitive store. It mustn't be treated as replacing another one.
        let same_file =
            from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase();
        if to.exists() && !same_file {
            if !replace_existing {
                return Err(ErrorCode::AlreadyExists);
            }
            if to.is_dir() {
                return Err(ErrorCode::AccessDenied);
            }
            fs::remove_file(to).map_err(|_| ErrorCode::IoError)?;
        }
        fs::rename(from, to).map_err(|_| ErrorCode::IoError)?;
        Ok((None, 0))
    }

    fn resolve(root: &Path, path: &str) -> PathBuf {
        root.join(path.trim_start_matches('/'))
    }

    fn info(path: &Path, meta: &fs::Metadata) -> FileInfo {
        FileInfo {
            name: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size_bytes: if meta.is_dir() { 0 } else { meta.len() as i64 },
            is_directory: meta.is_dir(),
            last_modified_ms: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }

    fn list(root: &Path, dir: &Path) -> DirectoryResponse {
        let fail = |code: ErrorCode| DirectoryResponse {
            success: false,
            error_code: code as i32,
            ..Default::default()
        };
        // As on Android 11+
        for restricted in ["Android/data", "Android/obb"] {
            if dir.to_string_lossy().to_lowercase()
                == root.join(restricted).to_string_lossy().to_lowercase()
            {
                return fail(ErrorCode::AccessDenied);
            }
        }
        match fs::metadata(dir) {
            Err(_) => return fail(ErrorCode::NotFound),
            Ok(m) if !m.is_dir() => return fail(ErrorCode::NotADirectory),
            Ok(_) => {}
        }
        let files = fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|e| Some(info(&e.path(), &e.metadata().ok()?)))
            .collect();
        DirectoryResponse {
            success: true,
            files,
            ..Default::default()
        }
    }

    fn stat(root: &Path, path: &Path) -> StatResponse {
        match fs::metadata(path) {
            Ok(meta) => {
                let mut i = info(path, &meta);
                if path == root {
                    i.name.clear();
                }
                StatResponse {
                    success: true,
                    info: Some(i),
                    ..Default::default()
                }
            }
            Err(_) => StatResponse {
                success: false,
                error_code: ErrorCode::NotFound as i32,
                ..Default::default()
            },
        }
    }

    fn read(path: &Path, offset: i64, max_bytes: i32) -> FileReadResponse {
        let fail = |code: ErrorCode| FileReadResponse {
            success: false,
            error_code: code as i32,
            ..Default::default()
        };
        if max_bytes <= 0 || max_bytes as u32 > MAX_READ {
            return fail(ErrorCode::InvalidRequest);
        }
        let Ok(mut file) = fs::File::open(path) else {
            return fail(ErrorCode::NotFound);
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0) as i64;
        let mut data = vec![0u8; max_bytes as usize];
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        let mut got = 0;
        while got < data.len() {
            match file.read(&mut data[got..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        data.truncate(got);
        FileReadResponse {
            success: true,
            data,
            total_file_size: len,
            eof: offset + got as i64 >= len,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod volume_tests {
    use super::PhoneClient;
    use crate::windroid::StorageVolume;
    use std::fs;

    #[test]
    fn addresses_each_volume_by_its_id() {
        let base = std::env::temp_dir().join(format!("windroidfs-volumes-{}", std::process::id()));
        let (internal, card) = (base.join("internal"), base.join("card"));
        fs::create_dir_all(&internal).unwrap();
        fs::create_dir_all(&card).unwrap();
        fs::write(internal.join("phone.txt"), b"phone").unwrap();
        fs::write(card.join("card.txt"), b"card").unwrap();
        let volume = StorageVolume {
            id: "1234-ABCD".into(),
            label: "SD card".into(),
            removable: true,
            ..Default::default()
        };
        let phone = PhoneClient::local_with_volumes(internal, vec![(volume, card)]);

        let volumes = phone.storage_volumes().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].label, "SD card");

        let names = |client: &PhoneClient| -> Vec<String> {
            client
                .list_dir("/")
                .unwrap()
                .into_iter()
                .map(|f| f.name)
                .collect()
        };
        assert_eq!(names(&phone), ["phone.txt"]);
        let sd = phone.on_volume("1234-ABCD");
        assert_eq!(sd.volume_id(), "1234-ABCD");
        assert_eq!(names(&sd), ["card.txt"]);
        assert_eq!(phone.volume_id(), "");
        let _ = fs::remove_dir_all(&base);
    }
}
