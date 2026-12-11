use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../../packages/binary-protocol/windroid.proto");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    prost_build::Config::new()
        .out_dir(&out_dir)
        .compile_protos(
            &["../../packages/binary-protocol/windroid.proto"],
            &["../../packages/binary-protocol/"],
        )
        .unwrap();

    embed_icon(&out_dir);
    embed_manifest();

    // Link WinFsp's DLL as delay-loaded. Without this the .exe would fail to start at all on a machine without WinFsp, instead of starting and falling back to the WebDAV mount.
    // The DLL is only loaded when the WinFsp code first runs (see winfsp_fs::load_winfsp).
    winfsp::build::winfsp_link_delayload();

    // That applies /DELAYLOAD to every target, including ones that never use WinFsp (the driver service, the library's tests), and the linker then warns (LNK4199) that it found nothing to delay-load.
    // LNK4199 only ever means nothing to do so silence it.
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/IGNORE:4199");
    }
}

/// Compile assets/icon.rc and hand the result to the linker, so both .exe files carry the WinDroidFS icon in Explorer, the taskbar and Alt+Tab
fn embed_icon(out_dir: &Path) {
    println!("cargo:rerun-if-changed=assets/icon.rc");
    println!("cargo:rerun-if-changed=assets/windroidfs.ico");
    println!("cargo:rerun-if-changed=assets/windroidfs-connected.ico");
    println!("cargo:rerun-if-changed=assets/windroidfs-busy.ico");
    println!("cargo:rerun-if-changed=assets/windroidfs-problem.ico");
    println!("cargo:rerun-if-env-changed=WINDROIDFS_RC");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return; // rc.exe is MSVC-only; other toolchains just skip the icon
    }

    let Some(rc) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; building without an exe icon");
        return;
    };

    let res = out_dir.join("icon.res");
    let status = Command::new(&rc)
        .args(["/nologo", "/fo"])
        .arg(&res)
        .arg("assets/icon.rc")
        .status();

    match status {
        Ok(s) if s.success() => {
            // Applies to the binaries only - the lib target has nothing to link an icon into.
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        Ok(s) => println!("cargo:warning=rc.exe failed ({s}); building without an exe icon"),
        Err(e) => {
            println!("cargo:warning=could not run rc.exe ({e}); building without an exe icon")
        }
    }
}

// Embed manifest to prevent unnecessary DPI scaling
fn embed_manifest() {
    println!("cargo:rerun-if-changed=assets/windroidfs.manifest");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let manifest =
        Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets/windroidfs.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );
}

/// `$WINDROIDFS_RC` wins if set; otherwise take the newest Windows SDK's x64 rc.exe.
fn find_rc_exe() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("WINDROIDFS_RC") {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }

    let mut candidates: Vec<PathBuf> = ["ProgramFiles(x86)", "ProgramFiles"]
        .iter()
        .filter_map(env::var_os)
        .map(|root| PathBuf::from(root).join("Windows Kits/10/bin"))
        .filter_map(|bin| std::fs::read_dir(bin).ok())
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("10."))
        .map(|entry| entry.path())
        .collect();

    candidates.sort();
    candidates
        .iter()
        .rev()
        .map(|version_dir| version_dir.join("x64/rc.exe"))
        .find(|rc| rc.is_file())
}
