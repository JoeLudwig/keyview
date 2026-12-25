//! Keeps the installed copy (see `service`) up to date with the latest GitHub release.
//!
//! The running process downloads the new exe, frees the port, swaps the files and starts the
//! new one. It only exits once the new one answers; otherwise it swaps back and carries on.

use crate::{DEFAULT_PORT, service};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};

/// Release number, set by the release workflow. Local builds have none; they never update
/// by themselves, only when asked to in the web page.
const BUILD: Option<&str> = option_env!("KEYVIEW_BUILD");
/// Overridable at compile time only, to test updates against a local server.
const LATEST: &str = match option_env!("KEYVIEW_UPDATE_URL") {
    Some(url) => url,
    None => "https://api.github.com/repos/JoeLudwig/keyview/releases/latest",
};

const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// After a failed check, for instance because the network isn't up yet right after sign-in.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
const START_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_SIZE: u64 = 100 << 20;

pub fn version() -> String {
    BUILD.map_or("dev".into(), |b| format!("0.1.{b}"))
}

fn build() -> u64 {
    BUILD.and_then(|b| b.parse().ok()).unwrap_or(0)
}

#[derive(Clone, Default)]
pub struct Status {
    pub busy: bool,
    pub message: String,
    /// The server is about to be replaced by this release.
    pub restart: Option<u64>,
    /// Also show this to clients that connect later.
    pub sticky: bool,
}

pub struct Updater {
    /// The installed exe, if that is what is running.
    exe: Option<PathBuf>,
    status: watch::Sender<Status>,
    running: Mutex<()>,
}

impl Updater {
    pub fn new(background: bool) -> Updater {
        let canonical = |p: PathBuf| p.canonicalize().ok();
        let current = std::env::current_exe().ok().and_then(canonical);
        let installed = service::target().ok().and_then(canonical);
        let exe = current.filter(|c| background && Some(c) == installed.as_ref());
        Updater { exe, status: watch::Sender::new(Status::default()), running: Mutex::new(()) }
    }

    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    /// Checks now and then periodically, for as long as the process runs.
    pub async fn run(self: Arc<Self>) {
        let Some(exe) = self.exe.clone() else { return };
        // Left behind by the update that started us. The previous process may still be exiting.
        tokio::task::spawn_blocking(move || {
            let old = sibling(&exe, "old.exe");
            for _ in 0..30 {
                if !old.exists() || std::fs::remove_file(&old).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        if BUILD.is_none() {
            return;
        }
        loop {
            let ok = self.update(false).await;
            tokio::time::sleep(if ok { CHECK_EVERY } else { RETRY_AFTER }).await;
        }
    }

    /// Looks for a newer release and prepares it. Returns false if that failed.
    pub async fn update(&self, manual: bool) -> bool {
        let Ok(_running) = self.running.try_lock() else { return true };
        if self.status.borrow().restart.is_some() {
            return true;
        }
        let Some(exe) = self.exe.clone() else {
            self.say("Only the copy installed with --service can update itself.");
            return true;
        };
        if manual {
            self.status.send_replace(Status { busy: true, message: "Checking for updates…".into(), ..Default::default() });
        }
        let result = tokio::task::spawn_blocking(move || prepare(&exe, manual)).await;
        match result.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(Some(build)) => {
                self.status.send_replace(Status {
                    busy: true,
                    message: format!("Updating to 0.1.{build}…"),
                    restart: Some(build),
                    sticky: false,
                });
                true
            }
            Ok(None) => {
                if manual {
                    self.say("keyview is up to date.");
                }
                true
            }
            Err(e) => {
                if manual {
                    self.say(&format!("Update failed: {e}"));
                }
                false
            }
        }
    }

    /// Resolves when a new version is ready and the server should make way for it.
    pub async fn restart_requested(&self) -> u64 {
        let mut status = self.subscribe();
        let ready = status.wait_for(|s| s.restart.is_some()).await.expect("sender is in self");
        ready.restart.expect("just checked")
    }

    /// Call with the port free. Returns true if the new version took over.
    pub async fn hand_over(&self, build: u64) -> bool {
        let exe = self.exe.clone().expect("only an installed copy gets this far");
        let result = tokio::task::spawn_blocking(move || {
            let result = replace(&exe, build);
            if result.is_err() {
                // Don't try this one again until there is a newer release or someone asks.
                let _ = std::fs::write(sibling(&exe, "skip"), build.to_string());
            }
            result
        });
        match result.await.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(()) => true,
            Err(e) => {
                let message = format!("Update to 0.1.{build} failed, still running {}: {e}", version());
                self.status.send_replace(Status { message, sticky: true, ..Default::default() });
                false
            }
        }
    }

    fn say(&self, message: &str) {
        self.status.send_replace(Status { message: message.into(), ..Default::default() });
    }
}

/// Files the updater can leave next to the installed exe.
pub fn leftovers(exe: &Path) -> [PathBuf; 3] {
    ["old.exe", "new.exe", "skip"].map(|s| sibling(exe, s))
}

fn sibling(exe: &Path, extension: &str) -> PathBuf {
    exe.with_extension(extension)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// "sha256:<hex>", calculated by GitHub.
    digest: Option<String>,
}

/// Downloads the latest release to `keyview.new.exe` if it is newer, and returns its number.
fn prepare(exe: &Path, manual: bool) -> Result<Option<u64>, String> {
    let agent = agent(Duration::from_secs(120));
    let mut response = match agent.get(LATEST).call() {
        // Nothing has been released yet.
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        r => r.map_err(|e| e.to_string())?,
    };
    let release: Release = response.body_mut().read_json().map_err(|e| e.to_string())?;
    let number = release_number(&release.tag_name).ok_or(format!("unexpected version {}", release.tag_name))?;
    if number <= build() {
        return Ok(None);
    }
    let skip = std::fs::read_to_string(sibling(exe, "skip")).unwrap_or_default();
    if !manual && skip == number.to_string() {
        return Ok(None);
    }

    let asset = release.assets.iter().find(|a| a.name == "keyview.exe").ok_or("the release has no keyview.exe")?;
    let expected = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or("the release has no checksum")?;
    let bytes = agent
        .get(&asset.browser_download_url)
        .call()
        .and_then(|mut r| r.body_mut().with_config().limit(MAX_SIZE).read_to_vec())
        .map_err(|e| e.to_string())?;
    let actual: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("the download is damaged".into());
    }
    std::fs::write(sibling(exe, "new.exe"), bytes).map_err(|e| e.to_string())?;
    Ok(Some(number))
}

fn release_number(tag: &str) -> Option<u64> {
    tag.strip_prefix("v0.1.")?.parse().ok()
}

/// Puts the new exe in place and starts it; undoes that if it doesn't come up.
fn replace(exe: &Path, build: u64) -> Result<(), String> {
    let (new, old) = (sibling(exe, "new.exe"), sibling(exe, "old.exe"));
    let rename = |from: &Path, to: &Path| std::fs::rename(from, to).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&old);
    // Windows doesn't allow overwriting a running exe, but it does allow renaming it.
    rename(exe, &old)?;
    let started = rename(&new, exe).and_then(|_| start(exe, build));
    if started.is_err() {
        let _ = std::fs::remove_file(exe);
        rename(&old, exe)?;
    }
    started
}

fn start(exe: &Path, build: u64) -> Result<(), String> {
    let mut child = service::spawn(exe).map_err(|e| e.to_string())?;
    let agent = agent(Duration::from_secs(2));
    let url = format!("http://127.0.0.1:{DEFAULT_PORT}/version");
    let deadline = Instant::now() + START_TIMEOUT;
    let error = loop {
        let answer = agent.get(&url).call().and_then(|mut r| r.body_mut().read_to_string());
        if answer.is_ok_and(|v| v == format!("0.1.{build}")) {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            break format!("it stopped right away ({status})");
        }
        if Instant::now() > deadline {
            break "it didn't respond".into();
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
}

fn agent(timeout: Duration) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // Windows' own TLS and certificates.
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(timeout))
        .user_agent("keyview")
        .build()
        .new_agent()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_release_numbers() {
        assert_eq!(release_number("v0.1.12"), Some(12));
        assert_eq!(release_number("v0.2.12"), None);
        assert_eq!(release_number("nightly"), None);
    }

    #[test]
    fn leftovers_are_next_to_the_exe() {
        let names = leftovers(Path::new(r"C:\x\keyview.exe"));
        assert_eq!(names[0], Path::new(r"C:\x\keyview.old.exe"));
        assert_eq!(names[2], Path::new(r"C:\x\keyview.skip"));
    }
}
