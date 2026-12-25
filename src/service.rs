//! Runs keyview in the background whenever the user signs in to Windows.
//!
//! This is a per-user startup entry, not a Windows service: it needs no administrator rights,
//! and runs as the user whose Steam settings it reads.

use crate::{DEFAULT_PORT, update};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::windows::io::{AsRawHandle, RawHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "keyview";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn install() -> Result<(), String> {
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    let target = target()?;
    stop(&target)?;
    if !wait_until(|| !answering()) {
        return Err(format!(
            "Port {DEFAULT_PORT} is already in use, probably by a keyview window. Close it and try again."
        ));
    }

    // Run from a copy, so the original can be moved, deleted or rebuilt.
    let same = source.canonicalize().ok() == target.canonicalize().ok();
    if !same {
        let copy = || {
            std::fs::create_dir_all(target.parent().expect("target has a folder"))?;
            std::fs::copy(&source, &target)
        };
        copy().map_err(|e| format!("Can't install to {}: {e}", target.display()))?;
    }
    for file in update::leftovers(&target) {
        let _ = std::fs::remove_file(file);
    }

    // At sign-in, conhost's headless mode is what keeps a console window from showing up.
    let system = std::env::var("SystemRoot").unwrap_or(r"C:\Windows".into());
    let conhost = format!(r"{system}\System32\conhost.exe");
    let (run, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY).map_err(|e| e.to_string())?;
    run.set_value(NAME, &format!(r#""{conhost}" --headless "{}" --background"#, target.display()))
        .map_err(|e| format!("Can't add the startup entry: {e}"))?;

    spawn(&target).map_err(|e| format!("Installed, but can't start it: {e}"))?;
    if !wait_until(answering) {
        return Err("Installed, but it isn't answering. Run keyview without options to see why.".into());
    }

    println!("Installed to {}", target.display());
    println!("keyview is running now, and will start whenever you sign in to Windows.\n");
    println!("  On this PC:       http://127.0.0.1:{DEFAULT_PORT}/");
    if let Some(ip) = lan_address() {
        println!("  On your network:  http://{ip}:{DEFAULT_PORT}/");
    }
    println!("\nIf Windows asks about network access, allow it. To undo this: keyview --remove-service");
    Ok(())
}

pub fn remove() -> Result<(), String> {
    let run = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY).map_err(|e| e.to_string())?.0;
    match run.delete_value(NAME) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("Can't remove the startup entry: {e}"));
        }
        _ => {}
    }
    let target = target()?;
    stop(&target)?;
    for file in update::leftovers(&target) {
        let _ = std::fs::remove_file(file);
    }
    // A stopped process can hold on to its file for a moment. When run from the installed
    // copy itself this can't succeed, so then just say what is left.
    if target.exists() && !wait_until(|| std::fs::remove_file(&target).is_ok()) {
        println!("Removed from startup. You can delete {} yourself.", target.display());
        return Ok(());
    }
    // Only removes the folder if it is empty.
    let _ = std::fs::remove_dir(target.parent().expect("target has a folder"));
    println!("keyview no longer starts with Windows.");
    Ok(())
}

/// Starts the installed copy in the background, right now.
pub fn spawn(target: &Path) -> std::io::Result<Child> {
    // Headless conhost quits when its input and output are redirected, so don't use that here.
    keep_output_private();
    Command::new(target)
        .arg("--background")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Where the installed copy lives.
pub fn target() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
    Ok(PathBuf::from(base).join(NAME).join("keyview.exe"))
}

/// Stops the installed copy if it is running, but no keyview started from elsewhere.
fn stop(target: &Path) -> Result<(), String> {
    let script = "Get-Process keyview -ErrorAction SilentlyContinue | \
        Where-Object { $_.Path -eq $env:KEYVIEW_TARGET -and $_.Id -ne $env:KEYVIEW_SELF } | \
        Stop-Process -Force; exit 0";
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("KEYVIEW_TARGET", target)
        .env("KEYVIEW_SELF", std::process::id().to_string())
        .stdin(Stdio::null())
        .status()
        .map(|_| ())
        .map_err(|e| format!("Can't stop the running copy: {e}"))
}

/// Child processes inherit our output even when given their own. The server would then hold it
/// open forever, and something like `keyview --service | more` would never finish.
fn keep_output_private() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    for handle in [std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        // SAFETY: only changes a flag on our own standard handles; invalid ones are rejected.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Connecting is the reliable test: Windows lets 0.0.0.0 and 127.0.0.1 share a port.
fn answering() -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, DEFAULT_PORT));
    TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok()
}

fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..20 {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// The address other devices can use. Connecting a UDP socket only picks a route; nothing is sent.
fn lan_address() -> Option<std::net::IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().ok()?.ip())
}
