mod games;
mod service;
mod steam;
mod update;

use axum::{
    Router,
    extract::{
        Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use serde_json::json;
use std::convert::Infallible;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use steam::Steam;
use tokio::sync::{Mutex, Semaphore};
use update::Updater;

const USAGE: &str = "keyview - shows the key bindings of your Steam games in a browser

  --port <n>      port to listen on (default 7878, or the next free one)
  --host <addr>   address to listen on (default 127.0.0.1; use 0.0.0.0 to allow
                  other devices on your network, such as a tablet)
  --steam <dir>   Steam folder (default: found through the registry)
  --no-browser    don't open the browser

  --service         install keyview so that it starts when you sign in to Windows, hidden,
                    on 0.0.0.0 and port 7878, and keeps itself up to date
  --remove-service  undo --service
  --version         print the version

--service and --remove-service can't be combined with other options.";

const DEFAULT_PORT: u16 = 7878;

/// How often the selected game's files are checked. Polling a few timestamps costs nothing
/// measurable and, unlike change notifications, can't miss files that get replaced or created.
const POLL: Duration = Duration::from_millis(500);
/// A file that stays unreadable for this many polls is an error, not a write in progress.
const ERROR_AFTER: u32 = 4;

/// Limits that keep a misbehaving device on the network from tying up this PC.
/// Open pages.
const MAX_CLIENTS: usize = 32;
/// HTTP requests in progress, and how long each may take. Open pages don't count.
const MAX_REQUESTS: usize = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Requests from the page are tiny.
const MAX_MESSAGE: usize = 4096;
/// Devices that go to sleep don't hang up, so ask whether they are still there.
const PING_EVERY: Duration = Duration::from_secs(20);
const GONE_AFTER: Duration = Duration::from_secs(45);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Finding the installed games reads a file per game, so share the result between clients.
const GAMES_MAX_AGE: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{e}");
        if std::env::args().any(|a| a == "--background") {
            std::process::exit(1);
        }
        // When double-clicked, the window would close before the message can be read.
        eprintln!("\nPress Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let (mut port, mut host, mut steam_dir, mut browser) = (None, "127.0.0.1".to_string(), None, true);
    let mut args = std::env::args().skip(1);
    let alone = args.len() == 1;
    let mut background = false;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value\n\n{USAGE}"));
        match arg.as_str() {
            "--port" => port = Some(value()?.parse::<u16>().map_err(|e| format!("--port: {e}"))?),
            "--host" => host = value()?,
            "--steam" => steam_dir = Some(PathBuf::from(value()?)),
            "--no-browser" => browser = false,
            "--service" if alone => return service::install(),
            "--remove-service" if alone => return service::remove(),
            "--service" | "--remove-service" => {
                return Err(format!("{arg} can't be combined with other options"));
            }
            // How the startup entry runs it. The port is fixed so that bookmarks keep working.
            "--background" => {
                background = true;
                host = "0.0.0.0".into();
                port = Some(DEFAULT_PORT);
                browser = false;
            }
            "--version" => {
                println!("{}", update::version());
                return Ok(());
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(format!("Unknown option {arg}\n\n{USAGE}")),
        }
    }

    let steam = match steam_dir {
        Some(dir) => Steam::at(dir).ok_or("--steam: that folder has no steamapps folder in it")?,
        None => Steam::locate().ok_or("Steam was not found. Use --steam <dir> to point to it.")?,
    };
    println!("Steam: {}", steam.root().display());

    let mut listener = listen(&host, port).await?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let local = if host == "0.0.0.0" { "127.0.0.1" } else { &host };
    let url = format!("http://{local}:{port}/");
    println!("keyview is running at {url}\nClose this window to stop it.");
    if browser {
        let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", &url]).spawn();
    }

    let updater = Arc::new(Updater::new(background));
    tokio::spawn(updater.clone().run());
    let app = Router::new()
        .route("/", get(|| async { Html(include_str!("../web/index.html")) }))
        .route("/version", get(|| async { update::version() }))
        .route("/ws", get(upgrade))
        .with_state(App {
            steam: Arc::new(steam),
            updater: updater.clone(),
            clients: Arc::new(Semaphore::new(MAX_CLIENTS)),
            games: Arc::default(),
        })
        .layer(middleware::from_fn_with_state(Arc::new(own_names(&host)), check_host));
    loop {
        // Leaving the select drops the listener, which frees the port for the new version.
        let build = tokio::select! {
            never = serve(listener, app.clone()) => match never {},
            build = updater.restart_requested() => build,
        };
        if updater.hand_over(build).await {
            std::process::exit(0);
        }
        listener = listen(&host, Some(port)).await?;
    }
}

async fn listen(host: &str, port: Option<u16>) -> Result<tokio::net::TcpListener, String> {
    let ports = port.map_or(DEFAULT_PORT..=DEFAULT_PORT + 10, |p| p..=p);
    let mut bound = Err("no port".to_string());
    for p in ports {
        bound = tokio::net::TcpListener::bind((host, p))
            .await
            .map_err(|e| format!("Can't listen on {host}:{p}: {e}"));
        if bound.is_ok() {
            break;
        }
    }
    bound
}

/// Like `axum::serve`, but with limits. A connection that gets upgraded to a WebSocket is done
/// as far as this is concerned; `client` has its own limits.
async fn serve(listener: tokio::net::TcpListener, app: Router) -> Infallible {
    let slots = Arc::new(Semaphore::new(MAX_REQUESTS));
    loop {
        let slot = slots.clone().acquire_owned().await.expect("never closed");
        let Ok((stream, _)) = listener.accept().await else {
            // Out of resources, or the other side already hung up.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let service = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            let connection = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, connection).await;
            drop(slot);
        });
    }
}

#[derive(Clone)]
struct App {
    steam: Arc<Steam>,
    updater: Arc<Updater>,
    clients: Arc<Semaphore>,
    /// The "games" message, and when it was made.
    games: Arc<Mutex<Option<(Instant, String)>>>,
}

impl App {
    async fn games(&self) -> String {
        // Held while scanning, so that simultaneous clients wait for one scan.
        let mut cache = self.games.lock().await;
        if let Some((made, message)) = &*cache
            && made.elapsed() < GAMES_MAX_AGE {
            return message.clone();
        }
        let steam = self.steam.clone();
        let games = tokio::task::spawn_blocking(move || steam.games()).await.unwrap_or_default();
        let message = json!({ "type": "games", "games": games }).to_string();
        *cache = Some((Instant::now(), message.clone()));
        message
    }
}

/// Names this server may be addressed by, besides IP addresses.
fn own_names(listen_host: &str) -> Vec<String> {
    let mut names = vec!["localhost".to_string(), listen_host.to_string()];
    if let Ok(pc) = std::env::var("COMPUTERNAME") {
        names.push(format!("{pc}.local"));
        names.push(pc);
    }
    names
}

/// Blocks DNS rebinding: a website can point its own domain at this PC, and the browser then
/// treats us as part of that site. The Host header still has the site's name, though.
async fn check_host(State(names): State<Arc<Vec<String>>>, request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST).and_then(|v| v.to_str().ok());
    if host.is_some_and(|h| host_allowed(h, &names)) {
        next.run(request).await
    } else {
        (StatusCode::FORBIDDEN, "Open keyview by IP address, localhost or this PC's name.").into_response()
    }
}

fn host_allowed(host: &str, names: &[String]) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    };
    // An address can't be rebound; only names can.
    let ipv6 = name.strip_prefix('[').and_then(|n| n.strip_suffix(']'));
    name.parse::<Ipv4Addr>().is_ok()
        || ipv6.is_some_and(|ip| ip.parse::<Ipv6Addr>().is_ok())
        || names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

async fn upgrade(ws: WebSocketUpgrade, headers: HeaderMap, State(app): State<App>) -> Response {
    // Browsers let any website connect to localhost sockets; only accept our own page.
    let text = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(origin) = text(header::ORIGIN) {
        let origin_host = origin.split_once("://").map(|(_, host)| host);
        if origin_host != text(header::HOST) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let Ok(slot) = app.clients.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Too many open pages.").into_response();
    };
    ws.max_message_size(MAX_MESSAGE).max_frame_size(MAX_MESSAGE).on_upgrade(async move |socket| {
        client(socket, app).await;
        drop(slot);
    })
}

/// Returns false if the client is gone, or doesn't read what it is sent.
async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(message)).await, Ok(Ok(())))
}

/// Each client picks its own game, so all state lives in its connection.
async fn client(mut socket: WebSocket, app: App) {
    let mut status = app.updater.subscribe();
    let mut hello = vec![json!({ "type": "version", "version": update::version() }).to_string(), app.games().await];
    let current = status.borrow_and_update().clone();
    if current.sticky {
        hello.push(json!({ "type": "update", "busy": false, "message": current.message }).to_string());
    }
    for message in hello {
        if !send(&mut socket, Message::text(message)).await {
            return;
        }
    }
    let mut watch: Option<Watch> = None;
    let mut timer = tokio::time::interval(POLL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            message = socket.recv() => { heard = Instant::now(); match message {
                Some(Ok(Message::Text(text))) => {
                    let request: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                    if let Some(id) = request["select"].as_u64() {
                        watch = u32::try_from(id).ok().and_then(games::find).map(Watch::new);
                        timer.reset_immediately();
                    }
                    if request["update"] == true {
                        let updater = app.updater.clone();
                        tokio::spawn(async move { updater.update(true).await });
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            } },
            _ = ping.tick() => {
                if heard.elapsed() > GONE_AFTER || !send(&mut socket, Message::Ping(Default::default())).await {
                    return;
                }
            }
            _ = status.changed() => {
                let now = status.borrow_and_update().clone();
                let message = json!({ "type": "update", "busy": now.busy, "message": now.message });
                // On a restart, hang up so that the page reconnects to the new version.
                if !send(&mut socket, Message::text(message.to_string())).await || now.restart.is_some() {
                    return;
                }
            }
            _ = timer.tick() => {
                if let Some(update) = watch.as_mut().and_then(|w| w.poll(&app.steam))
                    && !send(&mut socket, Message::text(update)).await {
                    return;
                }
            }
        }
    }
}

type Stamp = Vec<(PathBuf, Option<SystemTime>, u64)>;

struct Watch {
    game: &'static dyn games::Game,
    seen: Option<Stamp>,
    failures: u32,
    sent: Option<Result<games::Bindings, games::LoadError>>,
}

impl Watch {
    fn new(game: &'static dyn games::Game) -> Watch {
        Watch { game, seen: None, failures: 0, sent: None }
    }

    /// Returns a message for the client if the bindings changed.
    fn poll(&mut self, steam: &Steam) -> Option<String> {
        let stamp: Stamp = self
            .game
            .files(steam)
            .into_iter()
            .map(|p| {
                let meta = p.metadata().ok();
                let modified = meta.as_ref().and_then(|m| m.modified().ok());
                (p, modified, meta.map_or(0, |m| m.len()))
            })
            .collect();
        if self.seen.as_ref() == Some(&stamp) {
            return None;
        }
        let result = self.game.load(steam);
        if result.is_err() {
            // Possibly caught mid-write: leave `seen` alone so the next poll tries again.
            self.failures += 1;
            if self.failures < ERROR_AFTER {
                return None;
            }
        } else {
            self.failures = 0;
            self.seen = Some(stamp);
        }
        if self.sent.as_ref() == Some(&result) {
            return None;
        }
        let app_id = self.game.app_id();
        let message = match &result {
            Ok(b) => json!({ "type": "bindings", "app_id": app_id, "data": b }),
            Err(e) => {
                eprintln!("{}", e.detail);
                json!({ "type": "error", "app_id": app_id, "message": e.message })
            }
        };
        self.sent = Some(result);
        Some(message.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_own_hosts_are_allowed() {
        let names = ["localhost", "MyPC", "MyPC.local"].map(String::from);
        for host in ["127.0.0.1:7878", "192.168.1.5", "[::1]:7878", "[::1]", "localhost:7878", "mypc:7878", "MYPC.local"] {
            assert!(host_allowed(host, &names), "{host}");
        }
        for host in [
            "", "evil.example:7878", "localhost.evil.example", "mypc.evil.example", "127.0.0.1.evil.example",
            "127.0.0.1@evil.example", "evil.example#127.0.0.1", "[::1].evil.example",
        ] {
            assert!(!host_allowed(host, &names), "{host}");
        }
    }
}
