//! `emdx serve`: a web UI and JSON API over the same features and saved
//! displays as the CLI (`~/.config/emdx/config.json` is shared).

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context;
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use clap::Args;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use emdx_controller::{
    content, discovery, imaging,
    mdc::{self, content_player, Device, SleepTime, StorageKind, DEFAULT_CONNECT_TIMEOUT},
    schedule,
    thumbnail::{self, Endpoint},
    wol,
};

use crate::{
    config::{self, CliConfig, DisplayEntry, Target},
    saved_slideshow, settings,
};

mod access;

/// Biggest login request (a name and a password)
const LOGIN_BODY: usize = 4096;
pub(crate) use access::{CLI_KEY_HEADER, REQUESTED_WITH};

static INDEX_HTML: &str = include_str!("ui/index.html");
static APP_JS: &str = include_str!("ui/app.js");
static STYLE_CSS: &str = include_str!("ui/style.css");

#[derive(Args, Debug)]
pub(crate) struct ServeArgs {
    /// Port to listen on
    #[arg(long, default_value_t = 3001, env = "EMDX_PORT")]
    pub port: u16,
    /// Address to listen on (127.0.0.1: this computer only; use 0.0.0.0 for every interface)
    #[arg(long, default_value = "127.0.0.1", env = "EMDX_BIND")]
    pub bind: String,
    /// Seconds between background Wi-Fi scans, for the setup dialog's network list
    /// (0: only when asked)
    #[arg(long, default_value_t = 120, env = "EMDX_WIFI_SCAN_EVERY")]
    pub wifi_scan_every: u64,
    /// Another host name this server answers to (repeat it, or separate them with
    /// commas), e.g. the name of an HTTPS reverse proxy in front of it. This
    /// computer's own names and addresses always work.
    #[arg(long = "allowed-host", env = "EMDX_ALLOWED_HOSTS", value_delimiter = ',')]
    pub allowed_hosts: Vec<String>,
    /// Mark the session cookie `Secure` (sent over HTTPS only): for a server behind an
    /// HTTPS reverse proxy
    #[arg(long, env = "EMDX_SECURE_COOKIE")]
    pub secure_cookie: bool,
}

#[derive(Clone)]
struct App {
    config_path: PathBuf,
    /// One MDC session at a time per display (the EM32DX allows a single one)
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Where thumbnails the displays POST back are kept
    thumb_dir: PathBuf,
    /// The receiver's callback URL and the certificate to push before asking. The
    /// receiver itself belongs to [`drain_uploads`], which waits on it all the time.
    callback: Arc<Callback>,
    gallery: Gallery,
    /// Panel serial per saved display name, learned from its status or a thumbnail
    serials: Arc<Mutex<HashMap<String, String>>>,
    /// Whether a saved display is in portrait, as last read or set: a display posts
    /// thumbnails on its own too, and they are turned upright from this
    portraits: Arc<Mutex<HashMap<String, bool>>>,
    /// Tells open pages (`GET /api/events`) when a thumbnail arrives
    events: tokio::sync::broadcast::Sender<Value>,
    /// The image last sent to each display (a small JPEG), from this server or from
    /// the command line, shown until the display's own thumbnail of it arrives
    sent: Arc<Mutex<HashMap<String, SentPreview>>>,
    /// The latest Wi-Fi networks around this computer, scanned in the background
    wifi: Arc<WifiCache>,
    /// Names of displays just removed: requests still running for one of them
    /// (connecting, retrying, waiting for its session) stop at once
    /// ([`stop_when_removed`])
    removed: tokio::sync::broadcast::Sender<String>,
    /// Open sessions of the web accounts (see [`crate::accounts`])
    sessions: Arc<crate::accounts::Sessions>,
    /// What the command line sends with what it tells this server (written to
    /// `serve.url`, readable by this user only)
    cli_key: Arc<str>,
    /// What another computer must send to create the first account ([`new_setup_code`])
    setup_code: Arc<str>,
    /// The host names API requests may carry (see [`access::check_origin`])
    allowed_hosts: Arc<Vec<String>>,
    /// The session cookie is `Secure` (`--secure-cookie`)
    secure_cookie: bool,
}

/// The Wi-Fi list, kept up to date by [`scan_wifi_in_background`]
#[derive(Default)]
struct WifiCache {
    latest: Mutex<Option<WifiScan>>,
    /// Held while a scan runs: a second caller waits for it instead of scanning again
    scanning: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
struct WifiScan {
    result: Result<Vec<crate::wifi::WifiNetwork>, String>,
    at: chrono::DateTime<chrono::Local>,
}

impl WifiCache {
    fn json(&self) -> Value {
        let scanning = self.scanning.try_lock().is_err();
        match self
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            None => json!({ "available": null, "networks": [], "scanning": scanning }),
            Some(WifiScan { result, at }) => {
                let scanned_at = at.to_rfc3339();
                match result {
                    Ok(networks) => json!({
                        "available": true, "networks": networks,
                        "scannedAt": scanned_at, "scanning": scanning,
                    }),
                    Err(reason) => json!({
                        "available": false, "networks": [], "reason": reason,
                        "scannedAt": scanned_at, "scanning": scanning,
                    }),
                }
            }
        }
    }

    /// Scan now, or wait for the scan already running; `true` when a list is known
    async fn refresh(&self) -> bool {
        match self.scanning.try_lock() {
            Ok(_running) => {
                let scanned = tokio::task::spawn_blocking(crate::wifi::scan)
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|r| r)
                    .map_err(|e| format!("{e:#}"));
                if let Err(e) = &scanned {
                    emdx_controller::say_err!("⚠️  No Wi-Fi list: {e}");
                }
                let ok = scanned.is_ok();
                *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(WifiScan {
                    result: scanned,
                    at: chrono::Local::now(),
                });
                ok
            }
            // Someone else's scan: its result will do
            Err(_) => {
                drop(self.scanning.lock().await);
                self.latest
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|s| s.result.is_ok())
            }
        }
    }
}

/// Tell open pages when the saved displays change outside this server (`emdx
/// displays add/rename/remove`, setup from the command line…): the settings file is
/// checked every 2 seconds.
fn watch_saved_displays(app: App) {
    tokio::spawn(async move {
        let read = |path: &FsPath| std::fs::read(path).ok();
        let mut last = read(&app.config_path);
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let now = read(&app.config_path);
            if now != last {
                last = now;
                let _ = app.events.send(json!({ "type": "displays" }));
            }
        }
    });
}

/// Keep the Wi-Fi list fresh: a scan at start, then every `every`. When this
/// computer may not scan at all (e.g. not root on Linux), only every 10 minutes.
fn scan_wifi_in_background(app: App, every: Duration) {
    tokio::spawn(async move {
        loop {
            let ok = app.wifi.refresh().await;
            // Open setup dialogs show the new list
            let _ = app.events.send(json!({ "type": "wifi" }));
            if every.is_zero() {
                break;
            }
            tokio::time::sleep(if ok { every } else { Duration::from_secs(600) }).await;
        }
    });
}

impl App {
    /// Where the saved slideshows are kept (next to the settings)
    fn slideshows(&self) -> PathBuf {
        saved_slideshow::root(&self.config_path)
    }

    fn load(&self) -> Result<CliConfig, ApiError> {
        config::load(&self.config_path).map_err(ApiError::internal)
    }

    /// Change the saved displays in one go (see [`config::update`]), and tell open
    /// pages (`GET /api/events`) to reload their list: another tab may have added,
    /// removed or renamed one
    fn update<T>(
        &self,
        change: impl FnOnce(&mut CliConfig) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let out = config::update(&self.config_path, change)?;
        let _ = self.events.send(json!({ "type": "displays" }));
        Ok(out)
    }

    fn target(&self, name: &str) -> Result<Target, ApiError> {
        self.load()?
            .targets()
            .into_iter()
            .find(|t| t.name.as_deref() == Some(name))
            .ok_or_else(|| ApiError::not_found(format!("unknown display {name:?}")))
    }

    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    /// One session at a time per display. Keyed by its name, not its address: a
    /// display found at a new address meanwhile is still the same one.
    async fn lock(&self, t: &Target) -> tokio::sync::OwnedMutexGuard<()> {
        self.key_lock(&lock_key(t)).lock_owned().await
    }

    /// The display's session, unless a request is using it right now
    fn try_lock(&self, t: &Target) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.key_lock(&lock_key(t)).try_lock_owned().ok()
    }

    /// The panel serial learned for a saved display, if we ever read it
    fn serial_of(&self, name: &str) -> Option<String> {
        self.serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// The saved display's name when there is exactly one of them
    fn sole_display(&self) -> Option<String> {
        let cfg = self.load().ok()?;
        let mut names = cfg.displays.keys();
        let only = names.next()?.clone();
        names.next().is_none().then_some(only)
    }

    /// A renamed display keeps what was learned about it (serial, orientation)
    fn rename_state(&self, from: &str, to: &str) {
        let mut serials = self.serials.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(serial) = serials.remove(from) {
            serials.insert(to.to_string(), serial);
        }
        drop(serials);
        let mut portraits = self.portraits.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = portraits.remove(from) {
            portraits.insert(to.to_string(), p);
        }
        drop(portraits);
        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(preview) = sent.remove(from) {
            sent.insert(to.to_string(), preview);
        }
    }

    /// A removed display's learned state goes too: a new one saved later under the
    /// same name is another panel
    fn forget_state(&self, name: &str) {
        self.serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        self.portraits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        self.sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
    }

    fn remember_portrait(&self, name: &str, portrait: bool) {
        self.portraits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), portrait);
    }

    /// The saved display a panel serial belongs to
    fn display_with_serial(&self, serial: &str) -> Option<String> {
        let known = self
            .serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(_, s)| s.as_str() == serial)
            .map(|(name, _)| name.clone());
        known
    }

    /// The saved display at this address
    fn display_at(&self, ip: IpAddr) -> Option<String> {
        let cfg = self.load().ok()?;
        cfg.displays
            .iter()
            .find(|(_, d)| config::host_is(&d.host, ip))
            .map(|(name, _)| name.clone())
    }

    /// Clockwise turn that makes an upload from this panel upright: 90° for portrait,
    /// as the app does. `None` while the display's orientation is unknown.
    fn upright_degrees(&self, serial: &str) -> Option<u16> {
        let name = self.display_with_serial(serial)?;
        self.upright_degrees_of(&name)
    }

    fn upright_degrees_of(&self, name: &str) -> Option<u16> {
        let portrait = *self
            .portraits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)?;
        Some(if portrait { 90 } else { 0 })
    }

    fn remember_serial(&self, name: &str, serial: &str) {
        self.serials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), serial.to_string());
    }
}

/// What a display's lock is keyed by: its name, or its address when it has none
fn lock_key(t: &Target) -> String {
    match &t.name {
        Some(name) => format!("display:{name}"),
        None => format!("host:{}", t.host),
    }
}

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Status, message, and a machine-readable `reason` when there is one
/// (`wrong-pin`, `blocked`: the display answered but refused the login)
struct ApiError(StatusCode, String, Option<&'static str>);

impl ApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        ApiError(StatusCode::BAD_REQUEST, msg.into(), None)
    }
    fn not_found(msg: impl Into<String>) -> Self {
        ApiError(StatusCode::NOT_FOUND, msg.into(), None)
    }
    fn internal(e: impl Into<anyhow::Error>) -> Self {
        let e = e.into();
        let message = format!("{e:#}");
        match e.downcast_ref::<settings::LoginRefused>().map(|r| r.kind) {
            Some(settings::LoginRefusal::Blocked) => {
                ApiError(StatusCode::LOCKED, message, Some("blocked"))
            }
            Some(settings::LoginRefusal::WrongPin) => {
                ApiError(StatusCode::FORBIDDEN, message, Some("wrong-pin"))
            }
            None => ApiError(StatusCode::BAD_GATEWAY, message, None),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::internal(e)
    }
}

impl From<mdc::MdcError> for ApiError {
    fn from(e: mdc::MdcError) -> Self {
        ApiError::internal(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.1 });
        if let Some(reason) = self.2 {
            body["reason"] = json!(reason);
        }
        (self.0, Json(body)).into_response()
    }
}

type ApiResult = Result<Json<Value>, ApiError>;

fn ok(message: impl Into<String>) -> ApiResult {
    Ok(Json(json!({ "ok": true, "message": message.into() })))
}

// ─── Server ──────────────────────────────────────────────────────────────────

pub(crate) async fn run(args: ServeArgs) -> anyhow::Result<()> {
    // Logging is set up by main before we get here.
    let config_path = config::default_path()?;
    let thumb_dir = thumbnail::default_out_dir(&config_path);
    thumbnail::create_private_dir(&thumb_dir)
        .with_context(|| format!("creating the thumbnail folder {}", thumb_dir.display()))?;
    let receiver = start_receiver(&args.bind, &thumb_dir).await?;
    let config_path_for_sessions = config_path.clone();
    // The address it listens on is one of its names too
    let mut allowed_extra = args.allowed_hosts.clone();
    allowed_extra.push(args.bind.clone());
    let app = App {
        config_path,
        locks: Arc::default(),
        thumb_dir,
        callback: Arc::new(Callback::of(&receiver)),
        gallery: Gallery::default(),
        serials: Arc::default(),
        portraits: Arc::default(),
        events: tokio::sync::broadcast::channel(16).0,
        sent: Arc::default(),
        wifi: Arc::default(),
        removed: tokio::sync::broadcast::channel(16).0,
        // Remembered logins outlive a restart
        sessions: Arc::new(crate::accounts::Sessions::with_store(
            crate::accounts::sessions_path(&config_path_for_sessions),
        )),
        cli_key: new_key().into(),
        setup_code: new_setup_code().into(),
        allowed_hosts: Arc::new(access::allowed_hosts(&allowed_extra)),
        secure_cookie: args.secure_cookie,
    };
    // Only the saved displays may upload (read at each upload: one added, moved or
    // removed meanwhile counts at once)
    let saved = app.config_path.clone();
    receiver.accept_from(Arc::new(move |ip| {
        config::load(&saved)
            .is_ok_and(|cfg| cfg.displays.values().any(|d| config::host_is(&d.host, ip)))
    }));
    emdx_controller::say!(
        "📥 thumbnails: the saved displays upload to port {} (each one is given the address \
         it reaches this computer at)",
        receiver.port
    );
    drain_uploads(receiver, app.clone());
    watch_saved_displays(app.clone());
    scan_wifi_in_background(app.clone(), Duration::from_secs(args.wifi_scan_every));
    let addr: SocketAddr = format!("{}:{}", args.bind, args.port)
        .parse()
        .with_context(|| format!("invalid address {}:{}", args.bind, args.port))?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    if !addr.ip().is_loopback() {
        if app.accounts().is_ok_and(|a| a.is_empty()) {
            emdx_controller::say_err!(
                "⚠️  The web UI is open to the network on {addr}, and it has no login: anyone \
                 who can reach this computer can control the displays (even change their \
                 PINs). Add accounts with `emdx users add <name>`, or use --bind 127.0.0.1 \
                 (the default) to keep it local."
            );
        } else {
            emdx_controller::say_err!(
                "⚠️  The web UI is open to the network on {addr} over plain HTTP: logins work, \
                 but passwords cross the network unencrypted. Put it behind an HTTPS reverse \
                 proxy on a shared network."
            );
        }
    }
    emdx_controller::say!(
        "🌐 emdx web UI on http://{addr} (displays: {})",
        app.config_path.display()
    );
    if app.accounts().is_ok_and(|a| a.is_empty()) {
        emdx_controller::say!(
            "🔑 No account yet: the page offers to create the admin account. From another \
             computer, it asks for this setup code: {}",
            app.setup_code
        );
    }
    // Where the command line finds this server, to show what it sends (see
    // `crate::tell_serve`); gone when the server stops
    let url_file = serve_url_file(&app.config_path);
    let local = match addr.ip() {
        ip if ip.is_unspecified() => "127.0.0.1".to_string(),
        ip => ip.to_string(),
    };
    // Its address, then the key the command line sends with what it tells it (the
    // file is readable by this user only)
    let our_url = format!("http://{local}:{}\n{}\n", addr.port(), app.cli_key);
    if let Err(e) = config::write_private(&url_file, our_url.as_bytes()) {
        tracing::debug!("couldn't write {}: {e}", url_file.display());
    }
    // Removed only if it is still ours (another `emdx serve` may have started since)
    let forget_url = {
        let (url_file, our_url) = (url_file.clone(), our_url.clone());
        move || {
            if std::fs::read_to_string(&url_file).is_ok_and(|u| u == our_url) {
                let _ = std::fs::remove_file(&url_file);
            }
        }
    };
    let on_signal = forget_url.clone();
    let served = axum::serve(
        listener,
        router(app).into_make_service_with_connect_info::<SocketAddr>(),
    )
        .with_graceful_shutdown(async move {
            stop_signal().await;
            on_signal();
            // An open page keeps its event stream (`/api/events`) open for good, and a
            // graceful shutdown would wait for it forever: give requests a moment, then go
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                emdx_controller::log::flush_console();
                std::process::exit(0);
            });
        })
        .await;
    forget_url();
    served?;
    Ok(())
}

/// Ctrl+C, or the terminal closing (SIGHUP), or a service stop (SIGTERM)
#[cfg(unix)]
async fn stop_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let wait = |kind| async move {
        match signal(kind) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = wait(SignalKind::terminate()) => {}
        _ = wait(SignalKind::hangup()) => {}
    }
}

/// Ctrl+C or Ctrl+Break, or the console window closing, or the user logging off or
/// Windows shutting down. Windows ends the process ~5 s after a close, log-off or
/// shutdown event: enough to forget the URL file and stop serving.
#[cfg(windows)]
async fn stop_signal() {
    use tokio::signal::windows;
    macro_rules! wait {
        ($listen:expr) => {
            async {
                match $listen {
                    Ok(mut s) => {
                        s.recv().await;
                    }
                    Err(_) => std::future::pending::<()>().await,
                }
            }
        };
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = wait!(windows::ctrl_break()) => {}
        _ = wait!(windows::ctrl_close()) => {}
        _ = wait!(windows::ctrl_logoff()) => {}
        _ = wait!(windows::ctrl_shutdown()) => {}
    }
}

/// The image last sent to a display: a number counting the sends, and a small JPEG
type SentPreview = (u64, Vec<u8>);

/// The file `emdx serve` leaves its address in while it runs (next to the settings)
pub(crate) fn serve_url_file(config_path: &FsPath) -> PathBuf {
    config_path.with_file_name("serve.url")
}

impl App {
    /// Keep a small copy of the image just sent to `name`, and tell open pages: they
    /// show it until the display's own thumbnail arrives
    async fn record_sent(&self, name: &str, image: Vec<u8>) {
        let preview = tokio::task::spawn_blocking(move || {
            let img = emdx_controller::imaging::decode(&image)?.thumbnail(900, 900);
            emdx_controller::imaging::encode_jpeg(&img, 80)
        })
        .await;
        let Ok(Ok(preview)) = preview else { return };
        let id = {
            let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
            let id = sent.get(name).map_or(1, |(id, _)| id + 1);
            sent.insert(name.to_string(), (id, preview));
            id
        };
        let _ = self.events.send(json!({ "type": "sent", "display": name, "id": id }));
    }
}

/// The command line sent an image to this display (`crate::tell_serve`)
async fn sent_elsewhere(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult {
    // An image type, which a browser only sends cross-site after asking (CORS
    // preflight): another web page can't plant a preview here
    let image = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("image/"));
    if !image {
        return Err(ApiError::bad_request("send the image with an image/* content type"));
    }
    app.target(&name)?;
    app.record_sent(&name, body.to_vec()).await;
    ok("noted")
}

/// The preview of the image last sent to this display
async fn sent_image(State(app): State<App>, Path(name): Path<String>) -> Response {
    let sent = app.sent.lock().unwrap_or_else(|e| e.into_inner());
    match sent.get(&name) {
        Some((_, jpeg)) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            jpeg.clone(),
        )
            .into_response(),
        None => ApiError::not_found("nothing sent yet").into_response(),
    }
}

/// The display has to reach *us*, so the callback URL carries this machine's LAN address
async fn start_receiver(bind: &str, thumb_dir: &FsPath) -> anyhow::Result<Endpoint> {
    // A display must reach it from the network: never a loopback address (`--bind
    // 127.0.0.1` keeps the web UI local, not the receiver). Each display is then given
    // the address it reaches this machine at ([`Callback::url_for`]).
    let host = match bind.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) if !v4.is_unspecified() && !v4.is_loopback() => v4.to_string(),
        _ => emdx_controller::local_ip::get_local_ip(None),
    };
    if host.is_empty() {
        return Err(anyhow::anyhow!(
            "could not work out this machine's LAN address: the displays cannot upload without it"
        ));
    }
    // Like the ePaper app: HTTPS with a certificate pushed to the display before each
    // request (the display never uploaded over plain HTTP), on the app's own port
    // when it is free, otherwise a spare one
    Endpoint::start_secure(&host, thumbnail::SECURE_PORT, thumb_dir).await
}

fn router(app: App) -> Router {
    let r = Router::new()
        .route(
            "/",
            get(|| async { asset(INDEX_HTML, "text/html; charset=utf-8") }),
        )
        // The admin panel: the same page, which shows the panel at this address
        .route(
            "/admin",
            get(|| async { asset(INDEX_HTML, "text/html; charset=utf-8") }),
        )
        .route(
            "/app.js",
            get(|| async { asset(APP_JS, "text/javascript; charset=utf-8") }),
        )
        .route(
            "/style.css",
            get(|| async { asset(STYLE_CSS, "text/css; charset=utf-8") }),
        )
        .route("/api/displays", get(list_displays).post(add_display))
        .route(
            "/api/displays/{name}",
            axum::routing::patch(edit_display).delete(remove_display),
        )
        .route("/api/displays/{name}/default", post(make_default))
        .route("/api/displays/{name}/status", get(status))
        .route(
            "/api/displays/{name}/settings",
            axum::routing::put(set_settings),
        )
        .route("/api/displays/{name}/wake", post(wake))
        .route("/api/displays/{name}/sleep", post(sleep))
        .route("/api/displays/{name}/image", post(show_image))
        .route("/api/displays/{name}/slideshow", post(show_slideshow))
        .route(
            "/api/displays/{name}/slideshow/saved",
            get(saved_slideshow).put(save_slideshow),
        )
        .route(
            "/api/displays/{name}/slideshow/image/{id}",
            get(saved_slideshow_image),
        )
        .route(
            "/api/displays/{name}/slideshow/send",
            post(send_saved_slideshow),
        )
        .route("/api/displays/{name}/schedule", post(show_schedule))
        .route("/api/displays/{name}/identify", post(identify))
        .route("/api/displays/{name}/refresh-now", post(refresh_now))
        .route("/api/displays/{name}/empty-storage", post(empty_storage))
        .route("/api/displays/{name}/pairing-mode", post(pairing_mode))
        .route("/api/displays/{name}/change-pin", post(change_pin))
        .route(
            "/api/displays/{name}/thumbnail",
            get(last_thumbnail).post(fetch_thumbnail),
        )
        .route("/api/displays/{name}/thumbnail/image", get(thumbnail_image))
        .route("/api/displays/{name}/sent", post(sent_elsewhere))
        .route("/api/displays/{name}/sent/image", get(sent_image))
        .route("/api/displays/{name}/reset", post(reset))
        .route("/api/displays/{name}/forget", post(forget))
        .route("/api/discover", get(discover))
        .route("/api/features", get(features))
        // Small: a name and a password
        .route(
            "/api/login",
            post(access::login).layer(DefaultBodyLimit::max(LOGIN_BODY)),
        )
        .route("/api/logout", post(access::logout))
        .route("/api/me", get(access::me))
        .route("/api/history", get(access::history))
        .route(
            "/api/admin/settings",
            get(access::admin_settings).put(access::set_admin_settings),
        )
        .route(
            "/api/admin/first-account",
            post(access::first_account).layer(DefaultBodyLimit::max(LOGIN_BODY)),
        )
        .route("/api/admin/accounts", post(access::add_account))
        .route(
            "/api/admin/accounts/{name}",
            axum::routing::patch(access::edit_account).delete(access::remove_account),
        )
        .route("/api/wifi", get(wifi_networks))
        .route("/api/wifi/scan", post(rescan_wifi))
        .route("/api/events", get(events));
    #[cfg(feature = "ble")]
    let r = r
        .route("/api/ble/scan", get(ble::scan))
        .route("/api/ble/provision", post(ble::provision))
        .route("/api/displays/{name}/poe-plus-setup", post(ble::poe_plus_setup));
    // From the outside in: logged, then the login checked, then recorded in the
    // history (with who made it), then stopped if its display is removed meanwhile
    r.layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            stop_when_removed,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            access::record_history,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            access::require_login,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            access::check_origin,
        ))
        .layer(axum::middleware::from_fn(log_api_request))
        .with_state(app)
}

/// The display a `/api/displays/{name}/…` request works on (not the list, nor a
/// request on the entry itself such as its removal)
fn display_of_request(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/api/displays/")?;
    let (name, more) = rest.split_once('/')?;
    (!name.is_empty() && !more.is_empty()).then_some(name)
}

/// A request for a display stops as soon as that display is removed from emdx:
/// its connection attempts are dropped and the display's session lock released,
/// so removing an unreachable display doesn't wait for them.
async fn stop_when_removed(
    State(app): State<App>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(name) = display_of_request(req.uri().path()).map(str::to_string) else {
        return next.run(req).await;
    };
    let mut removed = app.removed.subscribe();
    let run = next.run(req);
    tokio::pin!(run);
    loop {
        tokio::select! {
            response = &mut run => return response,
            gone = removed.recv() => match gone {
                Ok(n) if n == name => {
                    return ApiError(
                        StatusCode::GONE,
                        format!("\"{name}\" was removed from emdx"),
                        Some("removed"),
                    )
                    .into_response();
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return run.await,
            },
        }
    }
}

/// One line when an API request arrives and one when it is answered, with how long
/// it took (a request can wait for another one's MDC session to the same display).
async fn log_api_request(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let path = req.uri().path().to_string();
    if !path.starts_with("/api/") {
        return next.run(req).await;
    }
    let method = req.method().clone();
    emdx_controller::say!("→ {method} {path}");
    let started = std::time::Instant::now();
    let mut response = next.run(req).await;
    // Live answers: never kept by the browser. Without this a browser may cache some
    // of them by itself (a `410 Gone` for a removed display, for one), and then never
    // ask again
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    emdx_controller::say!(
        "← {method} {path}: {} in {:.1}s",
        response.status().as_u16(),
        started.elapsed().as_secs_f64()
    );
    response
}

/// The UI files are built into the binary: `no-cache` makes the browser check for a
/// newer version every time, so a rebuilt `emdx serve` is picked up on reload
fn asset(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

/// The latest 2.4 GHz Wi-Fi networks around this computer, from the background
/// scan: `available` is `null` before the first scan ends, `false` when this
/// computer may not scan (on Linux: not root, no CAP_NET_ADMIN), and the setup
/// dialog then keeps its free Wi-Fi name field.
async fn wifi_networks(State(app): State<App>) -> ApiResult {
    Ok(Json(app.wifi.json()))
}

/// Scan now (or wait for the running scan), then the same answer as `GET /api/wifi`
async fn rescan_wifi(State(app): State<App>) -> ApiResult {
    app.wifi.refresh().await;
    let _ = app.events.send(json!({ "type": "wifi" }));
    Ok(Json(app.wifi.json()))
}

async fn features() -> Json<Value> {
    Json(json!({
        "bluetooth": cfg!(feature = "ble"),
        "version": env!("CARGO_PKG_VERSION"),
        "repository": env!("CARGO_PKG_REPOSITORY"),
        "license": env!("CARGO_PKG_LICENSE"),
    }))
}

/// 128 random bits as hex: the command line's key
fn new_key() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The code printed when the server starts, asked for to create the first account from
/// another computer: 50 random bits, too many to guess, in letters and digits that
/// aren't mistaken for one another (`XXXXX-XXXXX`)
fn new_setup_code() -> String {
    const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    // The low 62 bits of a v4 UUID are all random
    let random = uuid::Uuid::new_v4().as_u128();
    let code: String = (0..10)
        .map(|i| char::from(LETTERS[(random >> (i * 5)) as usize % 32]))
        .collect();
    format!("{}-{}", &code[..5], &code[5..])
}

// ─── Saved displays ──────────────────────────────────────────────────────────

async fn list_displays(State(app): State<App>) -> ApiResult {
    let cfg = app.load()?;
    let default = cfg.default_name().map(str::to_string);
    let list: Vec<Value> = cfg
        .displays
        .iter()
        .map(|(name, d)| {
            json!({
                "name": name,
                "host": d.host,
                "mac": d.mac,
                "pin": config::mask_pin(&d.pin),
                "default": default.as_deref() == Some(name),
            })
        })
        .collect();
    Ok(Json(json!(list)))
}

#[derive(Deserialize)]
struct NewDisplay {
    name: String,
    host: String,
    pin: String,
    #[serde(default)]
    mac: Option<String>,
    #[serde(default)]
    make_default: bool,
    /// Check that the display accepts the PIN first (and read its MAC)
    #[serde(default = "yes")]
    verify: bool,
}

fn yes() -> bool {
    true
}

async fn add_display(State(app): State<App>, Json(b): Json<NewDisplay>) -> ApiResult {
    config::validate_name(&b.name).map_err(|e| ApiError::bad_request(e.to_string()))?;
    // Before any login: a malformed PIN would only count as a wrong one on the display
    config::validate_pin(&b.pin).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let host = b.host.trim().to_string();
    if host.is_empty() {
        return Err(ApiError::bad_request("the IP address is required"));
    }
    let mut mac = b.mac.filter(|m| !m.trim().is_empty());
    if b.verify {
        // The same lock as the saved display at that address, if there is one
        let saved_as = app
            .load()?
            .displays
            .iter()
            .find(|(_, d)| d.host == host)
            .map(|(n, _)| n.clone());
        let _g = app
            .lock(&Target {
                name: saved_as,
                host: host.clone(),
                pin: b.pin.clone(),
                mac: None,
            })
            .await;
        let mut s = Device::new(&host, &b.pin)
            .connect(DEFAULT_CONNECT_TIMEOUT)
            .await
            .map_err(|e| {
                // Refused before the PIN is even sent: not a wrong PIN
                let hint = match &e {
                    mdc::MdcError::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
                        " (the display refused the connection before the PIN was checked: \
                         another app may be connected to it, or it is blocking logins after \
                         wrong PINs; wait a minute and try again)"
                    }
                    _ => "",
                };
                ApiError::bad_request(format!("could not log in to {host}: {e}{hint}"))
            })?;
        if mac.is_none() {
            mac = s.wifi_mac().await.ok();
        }
        s.close().await;
    }
    if mac.is_none() {
        mac = discovery::lookup_mac(&host).await;
    }
    app.update(|cfg| {
        if cfg.displays.contains_key(&b.name) {
            return Err(ApiError::bad_request(format!(
                "a display named {:?} already exists",
                b.name
            )));
        }
        cfg.upsert(
            &b.name,
            DisplayEntry {
                host,
                pin: b.pin,
                mac,
                bluetooth: None,
            },
            b.make_default,
        )
        .map_err(|e| ApiError::bad_request(e.to_string()))
    })?;
    ok(format!("Saved \"{}\"", b.name))
}

#[derive(Deserialize)]
struct DisplayEdit {
    #[serde(default)]
    rename: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    pin: Option<String>,
    #[serde(default)]
    mac: Option<String>,
}

async fn edit_display(
    State(app): State<App>,
    Path(name): Path<String>,
    Json(b): Json<DisplayEdit>,
) -> ApiResult {
    let final_name = app.update(|cfg| {
        let entry = cfg
            .displays
            .get_mut(&name)
            .ok_or_else(|| ApiError::not_found(format!("unknown display {name:?}")))?;
        if let Some(h) = b.host.filter(|h| !h.trim().is_empty()) {
            entry.host = h.trim().to_string();
        }
        if let Some(p) = b.pin.filter(|p| !p.is_empty()) {
            config::validate_pin(&p).map_err(|e| ApiError::bad_request(e.to_string()))?;
            entry.pin = p;
        }
        if let Some(m) = b.mac {
            entry.mac = Some(m.trim().to_string()).filter(|m| !m.is_empty());
        }
        let mut final_name = name.clone();
        if let Some(to) = b.rename.filter(|to| *to != name) {
            cfg.rename(&name, &to)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            final_name = to;
        }
        Ok(final_name)
    })?;
    if final_name != name {
        app.rename_state(&name, &final_name);
        // Its saved slideshow goes with it
        let _ = saved_slideshow::rename(&app.slideshows(), &name, &final_name);
    }
    Ok(Json(json!({ "ok": true, "name": final_name })))
}

async fn remove_display(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    app.update(|cfg| {
        cfg.remove(&name)
            .map_err(|e| ApiError::not_found(e.to_string()))
    })?;
    let _ = saved_slideshow::remove(&app.slideshows(), &name);
    app.forget_state(&name);
    // Stop whatever is still trying to reach it
    let _ = app.removed.send(name.clone());
    ok(format!("Removed \"{name}\""))
}

async fn make_default(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    app.update(|cfg| {
        cfg.set_default(&name)
            .map_err(|e| ApiError::not_found(e.to_string()))
    })?;
    ok(format!("\"{name}\" is now the default display"))
}

async fn discover(State(app): State<App>) -> ApiResult {
    let found = discovery::discover(Duration::from_secs(4), |_| {}).await?;
    // Saved displays the router gave a new address to: follow them by MAC
    let moved = config::update(&app.config_path, |cfg| {
        anyhow::Ok(
            cfg.relocate_by_mac(
                found
                    .iter()
                    .filter_map(|d| Some((d.mac.as_deref()?, d.host.as_str()))),
            ),
        )
    })
    .map_err(ApiError::internal)?;
    let cfg = app.load()?;
    if !moved.is_empty() {
        let _ = app.events.send(json!({ "type": "displays" }));
        for m in &moved {
            emdx_controller::say!(
                "📍 \"{}\" answered at {} (was {}): address updated",
                m.name,
                m.to,
                m.from
            );
        }
    }
    let list: Vec<Value> = found
        .into_iter()
        .map(|d| {
            let saved = cfg
                .displays
                .iter()
                .find(|(_, e)| e.host == d.host)
                .map(|(n, _)| n.clone());
            json!({
                "host": d.host, "name": d.name, "model": d.model,
                "serial": d.serial, "mac": d.mac, "saved": saved,
            })
        })
        .collect();
    Ok(Json(json!({ "displays": list, "moved": moved })))
}

// ─── Status and settings ─────────────────────────────────────────────────────

fn player_key(v: u8) -> &'static str {
    match v {
        content_player::MOBILE_CMS => "mobile",
        content_player::USB => "usb",
        content_player::VXT => "vxt",
        content_player::CUSTOM_APP => "custom-app",
        _ => "unknown",
    }
}

/// `landscape` or `portrait`, as reported by the display
fn orientation_key(portrait: bool) -> &'static str {
    if portrait {
        "portrait"
    } else {
        "landscape"
    }
}

/// `true` for `portrait`
fn parse_orientation(v: &str) -> Option<bool> {
    match v {
        "landscape" => Some(false),
        "portrait" => Some(true),
        _ => None,
    }
}

fn sleep_key(t: SleepTime) -> String {
    match t {
        SleepTime::Off => "off".into(),
        SleepTime::Minutes(m) => m.to_string(),
        // Minutes, like the presets
        SleepTime::Custom(v) => v.to_string(),
    }
}

async fn status(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    // Sequential probes: the EM32DX drops replies to back-to-back sessions
    let mut s = settings::connect(&t).await?;
    // connect() may have relocated the display to a new address (DHCP): report the
    // current one and tell open pages to refresh their list
    let host = app
        .target(&name)
        .map(|c| c.host)
        .unwrap_or_else(|_| t.host.clone());
    if host != t.host {
        let _ = app.events.send(json!({ "type": "displays" }));
    }
    let battery = s.battery().await.ok();
    let device_name = s.device_name().await.ok();
    let serial = s.serial_number().await.ok();
    if let Some(serial) = &serial {
        app.remember_serial(&name, serial);
    }
    let software = s.software_version().await.ok();
    let wifi_mac = s.wifi_mac().await.ok();
    let clock = s.clock().await.map(|c| {
        format!(
            "{}-{:02}-{:02} {:02}:{:02}",
            c.year, c.month, c.day, c.hour, c.minute
        )
    });
    let setup_done = s.setup_done().await.ok();
    let terms = s.terms().await.ok().and_then(|t| t.agreed);
    let player = s.content_player().await.ok();
    let portrait = s.portrait().await.ok();
    if let Some(p) = portrait {
        app.remember_portrait(&name, p);
    }
    let background = s.background_color().await.ok();
    let sleep_time = s.sleep_time().await.ok();
    let refresh = s.daily_refresh().await.ok();
    let standby = s.network_standby().await;
    let immediate_sleep = s.immediate_sleep().await.ok();
    let wired = s.wired().await.ok();
    // `None` (hidden) on a display without PoE+: it refuses the query
    let poe_plus = s.poe_plus().await.ok();
    let features = s.features().await.ok();
    let info: Vec<Value> = s
        .contact_info()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(code, value)| {
            json!({
                "label": mdc::contact_info_label(code)
                    .map_or_else(|| format!("0x{code:04X}"), str::to_string),
                "value": value,
            })
        })
        .collect();
    s.close().await;

    Ok(Json(json!({
        "name": name,
        "host": host,
        "battery": battery,
        "deviceName": device_name,
        "serial": serial,
        "software": software,
        "wifiMac": wifi_mac,
        "clock": clock,
        "setupDone": setup_done,
        "termsAccepted": terms,
        "settings": {
            "contentPlayer": player.map(player_key),
            "orientation": portrait.map(orientation_key),
            "backgroundColor": background.map(mdc::bg_color::name),
            "sleepTime": sleep_time.map(sleep_key),
            "dailyRefresh": refresh.map(|r| format!("{:02}:{:02}", r.hour, r.minute)),
            "networkStandby": standby,
            "sleepAfterUpdate": immediate_sleep,
            "network": wired.map(|w| if w { "wired" } else { "wifi" }),
            "poePlus": poe_plus,
            "sleepMode": sleep_time
                .zip(standby)
                .map(|(t, on)| settings::SleepMode::of(t, on).key()),
        },
        "features": features.map(|f| json!({
            "lowPowerWifi": f.low_power_wifi,
            "refreshByRefresh": f.refresh_by_refresh,
        })),
        "info": info,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsUpdate {
    content_player: Option<String>,
    orientation: Option<String>,
    /// `white`, `black`, `red`, `green`, `blue` or `yellow`
    background_color: Option<String>,
    sleep_time: Option<String>,
    daily_refresh: Option<String>,
    network_standby: Option<bool>,
    /// `sleep`, `deep-sleep` or `off` (sets the sleep time and network standby)
    sleep_mode: Option<String>,
    /// Sleep as soon as new content is shown
    sleep_after_update: Option<bool>,
    /// PoE+ (only turned on over the wired network, like the app)
    poe_plus: Option<bool>,
}

async fn set_settings(
    State(app): State<App>,
    Path(name): Path<String>,
    Json(b): Json<SettingsUpdate>,
) -> ApiResult {
    // Validate everything before talking to the display
    let player = b
        .content_player
        .as_deref()
        .map(|p| match p {
            "mobile" => Ok(content_player::MOBILE_CMS),
            "usb" => Ok(content_player::USB),
            "vxt" => Ok(content_player::VXT),
            "custom-app" => Ok(content_player::CUSTOM_APP),
            other => Err(ApiError::bad_request(format!(
                "unknown content player {other:?}"
            ))),
        })
        .transpose()?;
    let portrait = b
        .orientation
        .as_deref()
        .map(|o| {
            parse_orientation(o).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "unknown orientation {o:?}: use landscape or portrait"
                ))
            })
        })
        .transpose()?;
    let background = b
        .background_color
        .as_deref()
        .map(|c| {
            mdc::bg_color::parse(c).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "unknown background colour {c:?}: use {}",
                    mdc::bg_color::ALL
                        .iter()
                        .map(|(_, n)| *n)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })
        })
        .transpose()?;
    let sleep_time = b
        .sleep_time
        .as_deref()
        .map(settings::parse_sleep_time)
        .transpose()
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let refresh = match b.daily_refresh.as_deref() {
        None => None,
        Some(v) => match settings::parse_refresh(v) {
            Ok(Some(at)) => Some(at),
            Ok(None) => return Err(ApiError::bad_request("use the refresh-now action")),
            Err(e) => return Err(ApiError::bad_request(format!("{e:#}"))),
        },
    };

    let sleep_mode = b
        .sleep_mode
        .as_deref()
        .map(settings::SleepMode::parse)
        .transpose()
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;

    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let mut s = settings::connect(&t).await?;
    let mut changed = Vec::new();
    // PoE+ off took the display off the network (see `settings::PoeChange`)
    let mut gone = false;
    // One after the other; a failure says what was applied before it
    let applied: anyhow::Result<()> = async {
        if let Some(v) = player {
            s.set_content_player(v).await?;
            changed.push("content player");
        }
        if let Some(portrait) = portrait {
            s.set_portrait(portrait).await?;
            app.remember_portrait(&name, portrait);
            changed.push("orientation");
        }
        if let Some(colour) = background {
            s.set_background_color(colour).await?;
            changed.push("background colour");
        }
        if let Some(v) = sleep_time {
            if v == SleepTime::Off {
                settings::ensure_plugged_in(&mut s).await?;
            }
            s.set_sleep_time(v).await?;
            changed.push("sleep time");
        }
        if let Some(at) = refresh {
            s.set_daily_refresh(Some(at)).await?;
            changed.push("screen protection time");
        }
        if let Some(on) = b.network_standby {
            s.set_network_standby(on).await?;
            changed.push("network standby");
        }
        if let Some(mode) = sleep_mode {
            mode.apply(&mut s).await?;
            changed.push("sleep mode");
        }
        if let Some(on) = b.sleep_after_update {
            s.set_immediate_sleep(on).await?;
            changed.push("sleep after a content update");
        }
        if let Some(on) = b.poe_plus {
            if settings::apply_poe_plus(&mut s, on).await? == settings::PoeChange::OffAndGone {
                gone = true;
            }
            changed.push("PoE+");
        }
        Ok(())
    }
    .await;
    s.close().await;
    if let Err(e) = applied {
        let message = if changed.is_empty() {
            format!("{e:#}")
        } else {
            format!("{e:#} (already applied: {})", changed.join(", "))
        };
        return Err(ApiError(StatusCode::BAD_GATEWAY, message, None));
    }
    if changed.is_empty() {
        return Err(ApiError::bad_request("nothing to change"));
    }
    if gone {
        return ok(
            "PoE+ is off. The display dropped off the network before answering, as expected: \
             its wired network went with PoE+. To reach it again, press the Bluetooth button on \
             the back of the screen (the LED blinks blue) and use Set up a new display, with \
             its display PIN as the pairing PIN.",
        );
    }
    ok(format!("Updated {}", changed.join(", ")))
}

// ─── Actions ─────────────────────────────────────────────────────────────────

async fn wake(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let mac = t
        .mac
        .ok_or_else(|| ApiError::bad_request("no MAC address saved for this display"))?;
    wol::wake(&mac, Some(&t.host)).await?;
    ok(format!(
        "Wake-on-LAN sent to {mac}. It doesn't wake a display in deep sleep mode or on \
         the wired network: press its power button"
    ))
}

async fn sleep(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let before = Device::new(&t.host, &t.pin).sleep_now().await?;
    let deep = before.network_standby == Some(false);
    Ok(Json(json!({
        "ok": true,
        "message": match before.wake_by() {
            Some(mdc::WakeBy::Network) => "Asleep: Wake (Wake-on-LAN) or any action wakes it",
            Some(mdc::WakeBy::PowerButton) if deep => {
                "Asleep, in deep sleep mode: press its power button to wake it"
            }
            Some(mdc::WakeBy::PowerButton) => {
                "Asleep, on the wired network, where Wake-on-LAN doesn't work: press its \
                 power button to wake it"
            }
            None => "Asleep",
        },
        "deepSleep": deep,
        // Why only the power button wakes it, if so: `deep-sleep` or `wired`
        "powerButtonOnly": match before.wake_by() {
            Some(mdc::WakeBy::PowerButton) if deep => Some("deep-sleep"),
            Some(mdc::WakeBy::PowerButton) => Some("wired"),
            _ => None,
        },
    })))
}

/// `?fill=true`: crop the images to fill the whole screen (see [`crate::fill_screen`])
#[derive(Debug, Default, Deserialize)]
struct FillQuery {
    #[serde(default)]
    fill: bool,
}

async fn show_image(
    State(app): State<App>,
    Path(name): Path<String>,
    Query(q): Query<FillQuery>,
    mut form: Multipart,
) -> ApiResult {
    let mut upload = None;
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?
    {
        if field.name() == Some("image") {
            let bytes = field
                .bytes()
                .await
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            upload = Some(bytes.to_vec());
        }
    }
    let upload = upload.ok_or_else(|| ApiError::bad_request("no image in the upload"))?;
    let jpeg = tokio::task::spawn_blocking(move || {
        imaging::normalize_jpeg(&upload, imaging::QUALITY_DEFAULT)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let jpeg = if q.fill {
        crate::fill_screen(&t, vec![jpeg]).await?.remove(0)
    } else {
        jpeg
    };
    crate::push_image(&t, jpeg.clone(), "jpg", None).await?;
    app.record_sent(&name, jpeg).await;
    ok("Image sent; the display is refreshing")
}

/// A slideshow: `image` parts in the order shown, `interval` in minutes (5 to 1440),
/// optional `name`. Answers once the display has downloaded every image.
async fn show_slideshow(
    State(app): State<App>,
    Path(name): Path<String>,
    Query(q): Query<FillQuery>,
    mut form: Multipart,
) -> ApiResult {
    let mut images = Vec::new();
    let mut interval = None;
    let mut title = None;
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?
    {
        let field_name = field.name().unwrap_or_default().to_string();
        let bytes = field
            .bytes()
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        match field_name.as_str() {
            "image" => images.push(bytes.to_vec()),
            "interval" => interval = Some(String::from_utf8_lossy(&bytes).trim().to_string()),
            "name" => title = Some(String::from_utf8_lossy(&bytes).trim().to_string()),
            _ => {}
        }
    }
    if images.is_empty() {
        return Err(ApiError::bad_request("a slideshow needs at least 1 image"));
    }
    let interval = interval
        .as_deref()
        .ok_or_else(|| ApiError::bad_request("the interval is required"))
        .and_then(|v| content::SlideInterval::parse(v).map_err(ApiError::bad_request))?;
    let jpegs = tokio::task::spawn_blocking(move || {
        images
            .iter()
            .map(|i| imaging::normalize_jpeg(i, imaging::QUALITY_DEFAULT))
            .collect::<anyhow::Result<Vec<_>>>()
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let count = jpegs.len();
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let title = title
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "emdx slideshow".into());
    let jpegs = if q.fill {
        crate::fill_screen(&t, jpegs).await?
    } else {
        jpegs
    };
    crate::push_slideshow(&t, jpegs, interval, &title, None).await?;
    ok(format!(
        "Slideshow sent: {count} images, each shown for {interval}"
    ))
}

/// A schedule: one `at` field (`HH:MM`) and one `image` part per entry, paired in the
/// order sent, each image optionally followed by `fill` (`true` to crop it to fill the
/// screen; `?fill=true` crops them all); optional `name`. Answers once the display has downloaded every image.
async fn show_schedule(
    State(app): State<App>,
    Path(name): Path<String>,
    Query(q): Query<FillQuery>,
    mut form: Multipart,
) -> ApiResult {
    let mut images = Vec::new();
    let mut fills = Vec::new();
    let mut times = Vec::new();
    let mut title = None;
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?
    {
        let field_name = field.name().unwrap_or_default().to_string();
        let bytes = field
            .bytes()
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let text = || String::from_utf8_lossy(&bytes).trim().to_string();
        match field_name.as_str() {
            "image" => {
                images.push(bytes.to_vec());
                fills.push(q.fill);
            }
            "fill" => match fills.last_mut() {
                Some(fill) => *fill = q.fill || matches!(text().as_str(), "true" | "1"),
                None => return Err(ApiError::bad_request("fill comes after its image")),
            },
            "at" => times.push(text()),
            "name" => title = Some(text()),
            _ => {}
        }
    }
    if times.len() != images.len() {
        return Err(ApiError::bad_request(
            "every start time needs one image, and every image a start time",
        ));
    }
    let raw: Vec<(schedule::Entry, bool)> = times
        .iter()
        .zip(images)
        .zip(fills)
        .map(|((at, image), fill)| {
            Ok((
                schedule::Entry {
                    start: content::StartTime::parse(at)?,
                    image,
                },
                fill,
            ))
        })
        .collect::<Result<_, String>>()
        .map_err(ApiError::bad_request)?;
    let (raw, fills): (Vec<_>, Vec<_>) = raw.into_iter().unzip();
    schedule::check(&raw).map_err(ApiError::bad_request)?;
    let entries = tokio::task::spawn_blocking(move || {
        raw.into_iter()
            .map(|e| {
                Ok(schedule::Entry {
                    start: e.start,
                    image: imaging::normalize_jpeg(&e.image, imaging::QUALITY_DEFAULT)?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let count = entries.len();
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let title = title
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "emdx schedule".into());
    let entries = crate::fill_schedule(&t, entries, fills).await?;
    crate::push_schedule(&t, entries, &title, None).await?;
    ok(format!("Schedule sent: {count} start times"))
}

/// The saved slideshow, with a URL per image; an empty one when nothing is saved
fn saved_json(name: &str, saved: Option<saved_slideshow::Saved>) -> Value {
    let saved = saved.unwrap_or(saved_slideshow::Saved {
        name: String::new(),
        interval: 60,
        images: Vec::new(),
        fill: Vec::new(),
    });
    json!({
        "name": saved.name,
        "interval": saved.interval,
        "images": saved.images.iter().zip(saved.fills()).map(|(id, fill)| json!({
            "id": id,
            "url": format!("/api/displays/{name}/slideshow/image/{id}"),
            "fill": fill,
        })).collect::<Vec<_>>(),
    })
}

async fn saved_slideshow(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    app.target(&name)?;
    let saved = saved_slideshow::load(&app.slideshows(), &name).map_err(ApiError::internal)?;
    Ok(Json(saved_json(&name, saved)))
}

/// Replace the saved slideshow: `name`, `interval` (minutes, 5 to 1440), then one
/// `slide` part per image in order: a file for a new image, or the text `id:<id>`
/// for one already saved, each optionally followed by `fill` (`true` to crop that
/// image to fill the screen when sent). Nothing is sent to the display.
async fn save_slideshow(
    State(app): State<App>,
    Path(name): Path<String>,
    mut form: Multipart,
) -> ApiResult {
    app.target(&name)?;
    let (mut title, mut interval, mut slides) = (String::new(), None, Vec::new());
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?
    {
        let field_name = field.name().unwrap_or_default().to_string();
        let is_file = field.file_name().is_some();
        let bytes = field
            .bytes()
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let text = || String::from_utf8_lossy(&bytes).trim().to_string();
        match field_name.as_str() {
            "name" => title = text(),
            "interval" => interval = Some(text()),
            "slide" => {
                let image = if is_file {
                    saved_slideshow::SlideImage::New(bytes.to_vec())
                } else {
                    match text().strip_prefix("id:") {
                        Some(id) => saved_slideshow::SlideImage::Keep(id.to_string()),
                        None => {
                            return Err(ApiError::bad_request("a slide is a file or id:<image id>"))
                        }
                    }
                };
                slides.push(saved_slideshow::Slide { image, fill: false });
            }
            "fill" => match slides.last_mut() {
                Some(slide) => slide.fill = matches!(text().as_str(), "true" | "1"),
                None => return Err(ApiError::bad_request("fill comes after its slide")),
            },
            _ => {}
        }
    }
    let interval = interval
        .as_deref()
        .ok_or_else(|| ApiError::bad_request("the interval is required"))
        .and_then(|v| content::SlideInterval::parse(v).map_err(ApiError::bad_request))?;
    let dir = app.slideshows();
    let display = name.clone();
    let saved = tokio::task::spawn_blocking(move || {
        saved_slideshow::save(&dir, &display, &title, interval, slides)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(saved_json(&name, Some(saved))))
}

async fn saved_slideshow_image(
    State(app): State<App>,
    Path((name, id)): Path<(String, String)>,
) -> Response {
    if let Err(e) = app.target(&name) {
        return e.into_response();
    }
    match saved_slideshow::image(&app.slideshows(), &name, &id) {
        Ok(jpeg) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "max-age=86400"),
            ],
            Bytes::from(jpeg),
        )
            .into_response(),
        Err(_) => ApiError::not_found("no such image in the saved slideshow").into_response(),
    }
}

/// Send the saved slideshow to the display
/// Send the saved slideshow to the display, each image cropped or not as saved
async fn send_saved_slideshow(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let saved = saved_slideshow::load(&app.slideshows(), &name)
        .map_err(ApiError::internal)?
        .filter(|s| !s.images.is_empty())
        .ok_or_else(|| ApiError::bad_request("the slideshow has no image yet"))?;
    let interval =
        content::SlideInterval::from_minutes(saved.interval).map_err(ApiError::bad_request)?;
    let jpegs =
        saved_slideshow::jpegs(&app.slideshows(), &name, &saved).map_err(ApiError::internal)?;
    let count = jpegs.len();
    let title = if saved.name.is_empty() {
        "emdx slideshow".to_string()
    } else {
        saved.name.clone()
    };
    let _g = app.lock(&t).await;
    let jpegs = crate::fill_screen_where(&t, jpegs, saved.fills()).await?;
    crate::push_slideshow(&t, jpegs, interval, &title, None).await?;
    ok(format!(
        "Slideshow sent: {count} image{}, each shown for {interval}",
        if count == 1 { "" } else { "s" }
    ))
}

async fn identify(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let jpeg = crate::identification_image(&t, &name, None).await?;
    crate::push_image(&t, jpeg.clone(), "jpg", None).await?;
    app.record_sent(&name, jpeg).await;
    ok("Identification image sent")
}

async fn refresh_now(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let mut s = settings::connect(&t).await?;
    s.set_daily_refresh(None).await?;
    s.close().await;
    ok("Refreshing the screen")
}

/// The app's "Empty storage": the stored images and content (the display refuses
/// the certificate kinds of the same command)
async fn empty_storage(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let mut s = settings::connect(&t).await?;
    let erased = s.empty_storage(StorageKind::Files).await;
    s.close().await;
    erased?;
    ok("Erased")
}

/// Factory reset the display (a notice first, see `settings::forget_on_display`),
/// then remove it from emdx
async fn forget(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let done = {
        let _g = app.lock(&t).await;
        let mut check = GalleryCheck {
            app: &app,
            name: name.clone(),
            since: app.gallery.seen(),
        };
        settings::forget_on_display(&t, &mut check).await?.join(" ")
    };
    app.update(|cfg| {
        cfg.remove(&name)
            .map_err(|e| ApiError::not_found(e.to_string()))
    })?;
    let _ = saved_slideshow::remove(&app.slideshows(), &name);
    app.forget_state(&name);
    let _ = app.removed.send(name.clone());
    ok(format!("{done} \"{name}\" was removed from emdx."))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangePin {
    new_pin: String,
}

/// Change the PIN on the display, check it, then save it
async fn change_pin(
    State(app): State<App>,
    Path(name): Path<String>,
    Json(b): Json<ChangePin>,
) -> ApiResult {
    let new_pin = b.new_pin.trim().to_string();
    settings::check_new_pin(&new_pin).map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let t = app.target(&name)?;
    if new_pin == t.pin {
        return Err(ApiError::bad_request("that is already the display PIN"));
    }
    let _g = app.lock(&t).await;
    let reached = settings::change_pin_on_display(&t, &new_pin).await?;
    // Under its current name and address, even if it was renamed or moved meanwhile
    app.update(|cfg| {
        settings::save_changed_pin(cfg, &t, &reached, &new_pin).map_err(ApiError::internal)
    })?;
    ok("PIN is changed successfully. Remember it: if you forget it, the display has to be reset.")
}

async fn pairing_mode(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let mut s = settings::connect(&t).await?;
    s.turn_on_ble(settings::PAIRING_MODE_VALUE).await?;
    s.close().await;
    ok("Pairing mode on: the LED should blink blue. Set it up again with \"Set up a new display\".")
}

#[derive(Deserialize)]
struct ResetRequest {
    /// `settings` or `all` (the app's "Reset All")
    kind: String,
}

async fn reset(
    State(app): State<App>,
    Path(name): Path<String>,
    Json(b): Json<ResetRequest>,
) -> ApiResult {
    let kind = match b.kind.as_str() {
        "settings" => mdc::ResetKind::Settings,
        "all" => mdc::ResetKind::All,
        other => return Err(ApiError::bad_request(format!("unknown reset {other:?}"))),
    };
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let mut s = settings::connect(&t).await?;
    let confirmed = s.reset(kind).await?;
    s.close().await;
    let what = match kind {
        mdc::ResetKind::Settings => "Settings reset",
        // The app's "Reset All": settings and content, network and display PIN kept
        mdc::ResetKind::All => "Reset to default settings",
    };
    Ok(Json(json!({
        "ok": true,
        "confirmed": confirmed,
        "message": if confirmed {
            format!("{what} sent and acknowledged")
        } else {
            format!("{what} sent (the display restarted before confirming)")
        },
    })))
}

// ─── Bluetooth setup ─────────────────────────────────────────────────────────

#[cfg(feature = "ble")]
mod ble {
    use super::*;
    use std::convert::Infallible;
    use crate::history::Entry;
    use emdx_controller::{
        ble::{
            platform::{self as bluetooth, DisplayLink},
            proto::{self, StaticIp},
            session::{BleSession, NetworkPlan},
        },
        provision::{self, Plan, Timing},
    };
    use tokio_stream::{wrappers::UnboundedReceiverStream, StreamExt};

    pub(super) async fn scan(State(app): State<App>) -> ApiResult {
        let found = bluetooth::scan(Duration::from_secs(8)).await?;
        let saved = app.load()?;
        let list: Vec<Value> = found
            .into_iter()
            .map(|f| {
                json!({
                    "address": f.address, "name": f.name, "rssi": f.rssi,
                    "setupMode": f.in_setup_mode(),
                    "setUpBefore": f.advert.is_some_and(|a| a.configured),
                    // Set up before by emdx: the name it is saved under
                    "savedAs": saved.name_by_bluetooth(&f.address.to_string()),
                })
            })
            .collect();
        Ok(Json(json!(list)))
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct ProvisionRequest {
        name: String,
        /// The saved display this setup is for (set up again from its page): it may
        /// keep its name, and its entry is replaced
        #[serde(default)]
        replaces: Option<String>,
        #[serde(default)]
        address: Option<String>,
        #[serde(default)]
        pairing_pin: Option<String>,
        /// `wifi` (default), `wired` (dongle on the data USB port) or `poe-plus`
        /// (PoE+ dongle on the power USB port); the address is always automatic (DHCP)
        #[serde(default)]
        network: Option<String>,
        /// Wi-Fi network (2.4 GHz)
        #[serde(default)]
        ssid: Option<String>,
        /// A fixed address with its subnet mask (`192.168.1.50/24`, or the mask in
        /// `subnetMask`); omitted or empty: automatic (DHCP)
        #[serde(default)]
        ip: Option<String>,
        #[serde(default)]
        subnet_mask: Option<String>,
        #[serde(default)]
        gateway: Option<String>,
        /// Default: the gateway
        #[serde(default)]
        dns: Option<String>,
        #[serde(default)]
        password: Option<String>,
        #[serde(default)]
        accept_terms: bool,
        /// Decline the terms (also what happens when `acceptTerms` is false)
        #[serde(default)]
        decline_terms: bool,
        #[serde(default)]
        display_pin: Option<String>,
        #[serde(default)]
        device_name: Option<String>,
        /// `landscape` or `portrait`
        #[serde(default)]
        orientation: Option<String>,
        /// `off`, `5`, `10`, `20`, `30`, `60`
        #[serde(default)]
        sleep_time: Option<String>,
        #[serde(default)]
        network_standby: Option<bool>,
        /// `HH:MM`
        #[serde(default)]
        daily_refresh: Option<String>,
        /// Leave what the display shows: no identification image at the end
        #[serde(default)]
        no_placeholder: bool,
    }

    /// Runs the whole setup and streams progress as JSON lines:
    /// `{"msg": …}` …, then `{"done": {name, host}}` or `{"error": …}`.
    pub(super) async fn provision(
        State(app): State<App>,
        axum::Extension(user): axum::Extension<access::CurrentUser>,
        Json(req): Json<ProvisionRequest>,
    ) -> Response {
        // Recorded with what was asked, without the PINs and the Wi-Fi password
        let asked = serde_json::json!({
            "name": req.name, "network": req.network, "ssid": req.ssid, "ip": req.ip,
            "orientation": req.orientation, "sleepTime": req.sleep_time,
            "networkStandby": req.network_standby, "dailyRefresh": req.daily_refresh,
            "acceptTerms": req.accept_terms,
        });
        let entry = Entry::new(user.name.as_deref(), Some(&req.name), "Set up a display over Bluetooth");
        stream_setup(app, (entry, Some(asked)), move |app, tx| async move {
            run(&app, req, &tx).await
        })
    }

    /// PoE+ for a saved display on Wi-Fi, like the app's PoE+ switch: its settings are
    /// read, it is put in pairing mode, then set up again over Bluetooth with PoE+,
    /// keeping its name, display PIN, settings, terms and what it shows. Streams like
    /// [`provision`].
    pub(super) async fn poe_plus_setup(
        State(app): State<App>,
        axum::Extension(user): axum::Extension<access::CurrentUser>,
        Path(name): Path<String>,
    ) -> Response {
        let entry = Entry::new(user.name.as_deref(), Some(&name), "Set it up again with PoE+");
        stream_setup(app, (entry, None), move |app, tx| async move {
            let req = poe_plus_request(&app, &name, &tx).await?;
            run(&app, req, &tx).await
        })
    }

    /// Read what the new setup must keep, then pairing mode
    async fn poe_plus_request(
        app: &App,
        name: &str,
        tx: &tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> anyhow::Result<ProvisionRequest> {
        let say = |m: &str| {
            emdx_controller::say!("{m}");
            let _ = tx.send(json!({ "msg": m }));
        };
        let t = app.target(name).map_err(|e| anyhow::anyhow!(e.1))?;
        let _g = app.lock(&t).await;
        let mut s = settings::connect(&t).await?;
        say("📖 Reading its settings, to keep them through the new setup...");
        let current = async {
            if s.wired().await? {
                anyhow::bail!("it is already on the wired network: turn PoE+ on with its switch");
            }
            let portrait = s.portrait().await?;
            let sleep_time = s.sleep_time().await?;
            let standby = s.network_standby().await;
            let refresh = s.daily_refresh().await?;
            let device_name = s.device_name().await.ok();
            let terms = s.terms().await.ok().and_then(|t| t.agreed);
            Ok((portrait, sleep_time, standby, refresh, device_name, terms))
        }
        .await;
        let current = match current {
            Ok(c) => {
                say("🔵 Pairing mode...");
                let sent = s.turn_on_ble(settings::PAIRING_MODE_VALUE).await;
                s.close().await;
                sent?;
                c
            }
            Err(e) => {
                s.close().await;
                return Err(e);
            }
        };
        let (portrait, sleep_time, standby, refresh, device_name, terms) = current;
        // Recognized from an earlier setup: no need to pick it from a scan
        let address = app
            .load()
            .ok()
            .and_then(|cfg| cfg.displays.get(name).and_then(|d| d.bluetooth.clone()));
        Ok(ProvisionRequest {
            name: name.to_string(),
            replaces: Some(name.to_string()),
            address,
            // Set up before: its pairing PIN is its display PIN, which it keeps
            pairing_pin: Some(t.pin.clone()),
            network: Some("poe-plus".into()),
            ssid: None,
            ip: None,
            subnet_mask: None,
            gateway: None,
            dns: None,
            password: None,
            accept_terms: terms == Some(true),
            decline_terms: terms != Some(true),
            display_pin: Some(t.pin.clone()),
            device_name,
            orientation: Some(if portrait { "portrait" } else { "landscape" }.into()),
            sleep_time: Some(match sleep_time.minutes() {
                Some(m) => m.to_string(),
                None => "off".into(),
            }),
            network_standby: standby,
            daily_refresh: Some(format!("{:02}:{:02}", refresh.hour, refresh.minute)),
            no_placeholder: true,
        })
    }

    /// Run a setup on a thread of its own and stream its progress as JSON lines; its
    /// outcome goes to the history (`record`: the entry, and what was asked)
    fn stream_setup<F, Fut>(app: App, record: (Entry, Option<Value>), setup: F) -> Response
    where
        F: FnOnce(App, tokio::sync::mpsc::UnboundedSender<Value>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<Value>>,
    {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        // The setup flow holds non-Send callbacks across awaits: give it its
        // own thread and runtime
        std::thread::spawn(move || {
            // One setup at a time: two would fight over the Bluetooth adapter (and a
            // display), and the second would fail in confusing ways
            static RUNNING: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let Ok(_running) = RUNNING.try_lock() else {
                let _ = tx.send(json!({ "error": "another setup is already running: wait \
                    for it to finish (or fail) first" }));
                return;
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let result = match rt {
                Ok(rt) => rt.block_on(setup(app.clone(), tx.clone())),
                Err(e) => Err(e.into()),
            };
            let (mut entry, asked) = record;
            entry.details = asked;
            entry.ok = result.is_ok();
            entry.error = result.as_ref().err().map(|e| format!("{e:#}"));
            app.record_blocking(&entry);
            let _ = tx.send(match result {
                Ok(done) => json!({ "done": done }),
                Err(e) => json!({ "error": format!("{e:#}") }),
            });
        });
        let stream =
            UnboundedReceiverStream::new(rx).map(|v| Ok::<_, Infallible>(format!("{v}\n")));
        (
            [(header::CONTENT_TYPE, "application/x-ndjson")],
            Body::from_stream(stream),
        )
            .into_response()
    }

    async fn run(
        app: &App,
        req: ProvisionRequest,
        tx: &tokio::sync::mpsc::UnboundedSender<Value>,
    ) -> anyhow::Result<Value> {
        let say = |m: &str| {
            emdx_controller::say!("{m}");
            let _ = tx.send(json!({ "msg": m }));
        };
        config::validate_name(&req.name)?;
        let pin = req
            .pairing_pin
            .clone()
            .filter(|p| !p.is_empty())
            .context("the pairing PIN (under the QR code on the display) is required")?;
        config::validate_pin(&pin).context("the pairing PIN")?;
        // Required: the pairing PIN is only for the setup
        let display_pin = req
            .display_pin
            .clone()
            .filter(|p| !p.is_empty())
            .context("the display PIN (6 digits, asked on every connection) is required")?;
        config::validate_pin(&display_pin)?;
        if req.accept_terms && req.decline_terms {
            anyhow::bail!("accept or decline the terms, not both");
        }
        let network = match req.network.as_deref().unwrap_or("wifi") {
            "wifi" | "" => {
                let ssid = req
                    .ssid
                    .clone()
                    .filter(|s| !s.is_empty())
                    .context("the Wi-Fi network name is required")?;
                let password = req.password.clone().unwrap_or_default();
                proto::wifi_data(&ssid, &password)?;
                NetworkPlan::Wifi { ssid, password }
            }
            "wired" => NetworkPlan::Wired { poe: false },
            "poe-plus" => NetworkPlan::Wired { poe: true },
            other => anyhow::bail!("unknown network {other:?}: use wifi, wired or poe-plus"),
        };
        let fixed_ip = match req.ip.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(ip) => {
                let gateway = req
                    .gateway
                    .as_deref()
                    .filter(|g| !g.trim().is_empty())
                    .context("a fixed address needs the gateway")?;
                Some(StaticIp::parse(
                    ip,
                    req.subnet_mask.as_deref(),
                    gateway,
                    req.dns.as_deref(),
                )?)
            }
        };

        let address = match req.address.clone().filter(|a| !a.is_empty()) {
            Some(a) => a,
            None => {
                say("🔍 Looking for displays in Bluetooth setup mode...");
                let found: Vec<_> = bluetooth::scan(Duration::from_secs(8))
                    .await?
                    .into_iter()
                    .filter(emdx_controller::ble::Found::in_setup_mode)
                    .collect();
                match found.as_slice() {
                    [one] => one.address.clone(),
                    [] => anyhow::bail!(
                        "no display in Bluetooth pairing mode was found. {}",
                        settings::PAIRING_MODE_HELP
                    ),
                    _ => anyhow::bail!("several displays are in setup mode; pick one"),
                }
            }
        };
        // A name in use is only taken by the display saved under it (set up again,
        // recognized by its Bluetooth address), never by another one
        let saved = app.load().map_err(|e| anyhow::anyhow!(e.1))?;
        if saved.displays.contains_key(&req.name)
            && saved.name_by_bluetooth(&address.to_string()) != Some(req.name.as_str())
            && req.replaces.as_deref() != Some(req.name.as_str())
        {
            anyhow::bail!(
                "a display named {:?} already exists: pick another name, or remove it first",
                req.name
            );
        }

        let non_empty = |v: &Option<String>| v.clone().filter(|s| !s.trim().is_empty());
        let portrait = match non_empty(&req.orientation).as_deref() {
            None => None,
            Some(o) => Some(parse_orientation(o).with_context(|| {
                format!("unknown orientation {o:?}: use landscape or portrait")
            })?),
        };
        let sleep_time = non_empty(&req.sleep_time)
            .as_deref()
            .map(settings::parse_sleep_time)
            .transpose()?;
        let daily_refresh = match non_empty(&req.daily_refresh) {
            None => None,
            Some(v) => Some(
                settings::parse_refresh(&v)?
                    .context("the screen protection time is a time, HH:MM")?,
            ),
        };
        let plan = Plan {
            pin,
            network,
            address: fixed_ip,
            // The display is named like in emdx, unless told otherwise
            device_name: Some(
                req.device_name
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| req.name.clone()),
            ),
            new_pin: Some(display_pin),
            // Anything left out: the app's defaults
            settings: {
                let d = provision::SetupSettings::default();
                provision::SetupSettings {
                    portrait: portrait.unwrap_or(d.portrait),
                    sleep_time: sleep_time.unwrap_or(d.sleep_time),
                    network_standby: req.network_standby.unwrap_or(d.network_standby),
                    daily_refresh: daily_refresh.unwrap_or(d.daily_refresh),
                }
            },
        };
        let timing = Timing::default();
        let mut progress = |m: &str| say(m);

        say(&format!("🔗 Connecting to {address} over Bluetooth..."));
        let link =
            DisplayLink::connect(&address, plan.pin.parse().ok(), Duration::from_secs(30)).await?;
        let mut session = BleSession::new(link);
        let phase = provision::network_phase(&mut session, &plan, timing, &mut progress).await;
        session.into_link().close().await;
        let net = phase?;
        say(&format!("🌐 The display is on the network at {}", net.ip));

        let accept_flag = req.accept_terms && !req.decline_terms;
        let mut accept = |url: &str| -> anyhow::Result<bool> {
            say(&format!("📄 Terms & conditions: {url}"));
            if !accept_flag {
                say("   Declined.");
            }
            Ok(accept_flag)
        };
        let host = net.ip.to_string();
        let done = provision::finish_phase(
            &host,
            mdc::DEFAULT_PORT,
            &plan,
            timing,
            &mut progress,
            &mut accept,
        )
        .await?;

        let mac = match done.mac.clone() {
            Some(m) => Some(m),
            None => discovery::lookup_mac(&host).await,
        };
        // The same display saved before (same MAC or Bluetooth address) is replaced,
        // not saved twice
        let replaced = app
            .update(|cfg| {
                cfg.save_set_up(
                    &req.name,
                    DisplayEntry {
                        host: host.clone(),
                        pin: done.pin.clone(),
                        mac: mac.clone(),
                        bluetooth: Some(address.to_string()),
                    },
                )
                .map_err(ApiError::internal)
            })
            .map_err(|e| anyhow::anyhow!(e.1))?;
        for old in &replaced {
            say(&format!("   Replaces the earlier entry \"{old}\" (the same display)"));
            // Like a rename: what was learned about it and its saved slideshow follow
            // (when the new name has none), and requests still running under the old
            // name stop
            app.rename_state(old, &req.name);
            let _ = saved_slideshow::rename(&app.slideshows(), old, &req.name);
            let _ = saved_slideshow::remove(&app.slideshows(), old);
            let _ = app.removed.send(old.clone());
        }
        say(&format!("💾 Saved as \"{}\"", req.name));

        let target = Target {
            name: Some(req.name.clone()),
            host: host.clone(),
            pin: done.pin,
            mac,
        };
        let network_row = plan.network.row();
        if req.no_placeholder {
            say(&format!("🎉 Setup complete: {host}"));
            return Ok(json!({ "name": req.name, "host": host, "termsAccepted": done.terms_accepted }));
        }
        say("🖼  Showing the identification image...");
        let shown = async {
            let jpeg = crate::identification_image(&target, &req.name, Some(network_row)).await?;
            crate::push_image(&target, jpeg.clone(), "jpg", None).await?;
            app.record_sent(&req.name, jpeg).await;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = shown {
            say(&format!(
                "⚠️  Could not show the identification image ({e:#})"
            ));
        }
        say(&format!("🎉 Setup complete: {host}"));
        Ok(json!({ "name": req.name, "host": host, "termsAccepted": done.terms_accepted }))
    }
}

// ─── Thumbnails ──────────────────────────────────────────────────────────────

/// How long a display is given to POST its thumbnail back after being asked
const THUMBNAIL_WAIT: Duration = Duration::from_secs(45);

/// What the displays have uploaded, keyed by their serial number. A panel also
/// uploads on its own whenever what it shows changes, so this is filled by a
/// background drain rather than by the request that asked for one.
#[derive(Clone, Default)]
struct Gallery(Arc<Mutex<GalleryInner>>);

#[derive(Default)]
struct GalleryInner {
    /// serial -> (arrival number, upload)
    by_serial: HashMap<String, (u64, thumbnail::Upload)>,
    newest: Option<(u64, thumbnail::Upload)>,
    seen: u64,
}

impl Gallery {
    fn record(&self, upload: thumbnail::Upload) {
        let mut inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner.seen += 1;
        inner.newest = Some((inner.seen, upload.clone()));
        let at = inner.seen;
        inner
            .by_serial
            .insert(upload.device_id.clone(), (at, upload));
    }

    /// Uploads received so far; a caller compares against it to spot new ones
    fn seen(&self) -> u64 {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).seen
    }

    fn newest_since(&self, since: u64) -> Option<thumbnail::Upload> {
        let inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .newest
            .as_ref()
            .filter(|(at, _)| *at > since)
            .map(|(_, upload)| upload.clone())
    }

    /// The upload on record when exactly one panel has ever uploaded
    fn sole(&self) -> Option<thumbnail::Upload> {
        let inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if inner.by_serial.len() == 1 {
            inner.newest.clone().map(|(_, upload)| upload)
        } else {
            None
        }
    }

    /// What this panel last uploaded; with `since`, only something newer than that
    fn uploaded_by(&self, serial: &str, since: Option<u64>) -> Option<thumbnail::Upload> {
        let inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .by_serial
            .get(serial)
            .filter(|(at, _)| since.is_none_or(|since| *at > since))
            .map(|(_, upload)| upload.clone())
    }
}

#[derive(Clone)]
struct Callback {
    /// This machine's address when no better one is known
    local_ip: String,
    port: u16,
    cert_pem: Option<String>,
}

impl Callback {
    fn of(receiver: &Endpoint) -> Self {
        Callback {
            local_ip: receiver.local_ip.clone(),
            port: receiver.port,
            cert_pem: receiver.cert_pem.clone(),
        }
    }

    /// The upload URL for a display: this machine's address on that display's network
    fn url_for(&self, display_host: &str) -> String {
        let ip = emdx_controller::local_ip::get_local_ip(Some(display_host));
        let ip = if ip.is_empty() { &self.local_ip } else { &ip };
        thumbnail::callback_url(ip, self.port, self.cert_pem.is_some())
    }
}

/// Keep taking uploads: they arrive on their own, and a stale one left in the
/// queue would otherwise answer the next request instantly.
fn drain_uploads(mut receiver: Endpoint, app: App) {
    tokio::spawn(async move {
        loop {
            let Some(mut upload) = receiver.next().await else {
                break;
            };
            emdx_controller::say!(
                "📥 Thumbnail from {}{}",
                upload.device_id,
                match &upload.content_name {
                    Some(name) => format!(" ({name})"),
                    None => String::new(),
                }
            );
            // Upright before anyone sees it, asked for or not
            read_orientation(&app, &upload.device_id).await;
            match app.upright_degrees(&upload.device_id) {
                Some(0) => emdx_controller::say!("   Landscape: kept as sent"),
                Some(degrees) => match upload.rotate_saved(degrees).await {
                    Ok(_) => emdx_controller::say!("🔃 Rotated {degrees}° to show it upright"),
                    Err(e) => emdx_controller::say_err!("⚠️  Couldn't rotate it: {e:#}"),
                },
                None => emdx_controller::say!(
                    "   Orientation of this display not read yet: kept as sent"
                ),
            }
            let serial = upload.device_id.clone();
            // Whose it is: the saved display at the address it came from. Only that
            // ties a serial to a display (a serial alone could be anyone's)
            let display = upload
                .peer
                .and_then(|ip| app.display_at(ip))
                .or_else(|| app.display_with_serial(&serial));
            if let (Some(name), Some(_)) = (&display, upload.peer) {
                app.remember_serial(name, &serial);
            }
            app.gallery.record(upload);
            // Nobody listening is fine
            let _ = app.events.send(json!({
                "type": "thumbnail",
                "serial": serial,
                "display": display,
            }));
        }
    });
}

/// Server-sent events for the open pages: `thumbnail` when a display uploads one,
/// asked for or not (a display posts one by itself after redrawing)
async fn events(State(app): State<App>) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use tokio_stream::{wrappers::BroadcastStream, StreamExt as _};
    let stream = BroadcastStream::new(app.events.subscribe()).filter_map(|msg| {
        let msg = msg.ok()?;
        let kind = msg["type"].as_str().unwrap_or("message").to_string();
        Some(Ok::<_, std::convert::Infallible>(
            Event::default().event(kind).data(msg.to_string()),
        ))
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Read the orientation of the display that just uploaded, so its thumbnail is
/// turned the right way even after a change made elsewhere. When a request holds
/// the display's session it just read or set the orientation itself (and waiting
/// would deadlock "Ask the display", which holds it until the upload is recorded);
/// a display that doesn't answer isn't woken: the last known orientation is used.
async fn read_orientation(app: &App, serial: &str) {
    let Some(name) = app.display_with_serial(serial) else {
        return;
    };
    let Ok(t) = app.target(&name) else {
        return;
    };
    let Some(_g) = app.try_lock(&t) else {
        return;
    };
    let read = async {
        let mut s = Device::new(&t.host, &t.pin)
            .connect(Duration::from_secs(5))
            .await?;
        let portrait = s.portrait().await;
        s.close().await;
        portrait
    };
    match read.await {
        Ok(p) => {
            emdx_controller::say!("   {name:?} is in {}", orientation_key(p));
            app.remember_portrait(&name, p);
        }
        Err(e) => emdx_controller::say!(
            "   Couldn't read {name:?}'s orientation ({e:#}): using the last one known"
        ),
    }
}

/// Ask the display to photograph what it is showing, then wait for the upload
async fn fetch_thumbnail(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let t = app.target(&name)?;
    let _g = app.lock(&t).await;
    let (url, reply, upload) = ask_thumbnail(&app, &name, &t).await?;
    let relative = saved_relative(&upload)?;
    Ok(Json(json!({
        "ok": true,
        "message": "Received a thumbnail",
        "asked": url,
        "displayReply": reply,
        "thumbnail": thumbnail_json(&upload, &name, &relative),
    })))
}

/// Ask the display for a thumbnail and wait for its upload (`wait`, or
/// [`THUMBNAIL_WAIT`]). The caller holds the display's lock.
async fn ask_thumbnail_within(
    app: &App,
    name: &str,
    t: &Target,
    wait: Duration,
) -> Result<(String, Option<String>, thumbnail::Upload), ApiError> {
    let url = app.callback.url_for(&t.host);
    let cert_pem = app.callback.cert_pem.clone();
    let serial = app.serial_of(name);
    let since = app.gallery.seen();
    // The session stays open until the upload arrives, like the app's socket
    // Wakes the display with Wake-on-LAN when it doesn't answer
    let mut s = settings::connect(t).await?;
    let asked: anyhow::Result<_> = async {
        // What the upload needs to be turned upright (see `drain_uploads`)
        if let Ok(p) = s.portrait().await {
            app.remember_portrait(name, p);
        }
        if serial.is_none() {
            if let Ok(sn) = s.serial_number().await {
                app.remember_serial(name, &sn);
            }
        }
        if let Some(pem) = &cert_pem {
            s.push_cms_cert(pem).await?;
        }
        let reply = s.request_thumbnail(&url).await?;
        let upload = tokio::time::timeout(wait, async {
            loop {
                let found = match &serial {
                    Some(serial) => app.gallery.uploaded_by(serial, Some(since)),
                    None => app.gallery.newest_since(since),
                };
                if let Some(upload) = found {
                    return upload;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await;
        Ok((reply, upload))
    }
    .await;
    s.close().await;
    let (reply, upload) = asked?;
    let upload = upload.map_err(|_| {
        ApiError::internal(anyhow::anyhow!(
            "no thumbnail arrived within {}s: the display has to reach {url} from its own \
             network (check that this machine's firewall lets it in)",
            wait.as_secs()
        ))
    })?;
    app.remember_serial(name, &upload.device_id);
    Ok((url, reply, upload))
}

async fn ask_thumbnail(
    app: &App,
    name: &str,
    t: &Target,
) -> Result<(String, Option<String>, thumbnail::Upload), ApiError> {
    ask_thumbnail_within(app, name, t, THUMBNAIL_WAIT).await
}

/// [`settings::ScreenCheck`] through the receiver `emdx serve` always runs
struct GalleryCheck<'a> {
    app: &'a App,
    name: String,
    /// Uploads after this one are new
    since: u64,
}

impl settings::ScreenCheck for GalleryCheck<'_> {
    async fn showing(&mut self, device: &Target) -> anyhow::Result<Option<String>> {
        let (_, _, upload) =
            ask_thumbnail_within(self.app, &self.name, device, settings::THUMBNAIL_WAIT)
                .await
                .map_err(|e| anyhow::anyhow!(e.1))?;
        // What comes after this one, the display sent on its own
        self.since = self.app.gallery.seen();
        Ok(upload.content_name)
    }

    async fn next_drawn(&mut self, _: &Target, wait: Duration) -> anyhow::Result<Option<String>> {
        let serial = self.app.serial_of(&self.name);
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline {
            let found = match &serial {
                Some(serial) => self.app.gallery.uploaded_by(serial, Some(self.since)),
                None => self.app.gallery.newest_since(self.since),
            };
            if let Some(upload) = found {
                self.since = self.app.gallery.seen();
                return Ok(Some(upload.content_name.unwrap_or_default()));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(None)
    }
}

/// The thumbnail this display last sent us, whenever that was
async fn last_thumbnail(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    app.target(&name)?;
    let upload = match app.serial_of(&name) {
        Some(serial) => app.gallery.uploaded_by(&serial, None),
        // Nothing ties this name to a panel yet; with one saved display and one
        // panel that has ever uploaded, there is nothing to confuse it with
        None => match app.sole_display() {
            Some(only) if only == name => app.gallery.sole(),
            _ => None,
        },
    }
    .ok_or_else(|| ApiError::not_found("no thumbnail yet: ask the display"))?;
    let relative = saved_relative(&upload)?;
    Ok(Json(thumbnail_json(&upload, &name, &relative)))
}

/// The image itself, served from the thumbnail folder and nothing else
async fn thumbnail_image(
    State(app): State<App>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let file = match query.get("file") {
        Some(file) => file,
        None => return ApiError::bad_request("file=<device/name> is required").into_response(),
    };
    if let Err(e) = app.target(&name) {
        return e.into_response();
    }
    let path = match thumbnail::resolve_saved(&app.thumb_dir, file) {
        Some(path) => path,
        None => {
            return ApiError::bad_request(format!("not a saved thumbnail: {file:?}"))
                .into_response()
        }
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let ctype = match path.extension().and_then(|e| e.to_str()) {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    };
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Bytes::from(bytes),
    )
        .into_response()
}

fn saved_relative(upload: &thumbnail::Upload) -> Result<String, ApiError> {
    upload.relative_path().ok_or_else(|| {
        ApiError::internal(anyhow::anyhow!("the saved thumbnail has no usable path"))
    })
}

fn thumbnail_json(upload: &thumbnail::Upload, name: &str, relative: &str) -> Value {
    let mut json = upload.metadata_json();
    json["saved"] = json!(relative);
    json["image"] = json!(format!(
        "/api/displays/{name}/thumbnail/image?file={relative}"
    ));
    json
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client like emdx's own page: its changes carry `X-Requested-With: emdx`
    fn client() -> reqwest::Client {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(REQUESTED_WITH.0, reqwest::header::HeaderValue::from_static(REQUESTED_WITH.1));
        reqwest::Client::builder().default_headers(headers).build().unwrap()
    }

    #[test]
    fn refused_logins_are_not_unreachable() {
        let blocked = ApiError::from(settings::login_failed("Blocked"));
        assert_eq!(
            (blocked.0, blocked.2),
            (StatusCode::LOCKED, Some("blocked"))
        );
        // Context added on the way keeps the reason
        let wrong = ApiError::from(settings::login_failed("Incorrect PIN").context("status"));
        assert_eq!(
            (wrong.0, wrong.2),
            (StatusCode::FORBIDDEN, Some("wrong-pin"))
        );
        let other = ApiError::from(anyhow::anyhow!("No route to host"));
        assert_eq!((other.0, other.2), (StatusCode::BAD_GATEWAY, None));
    }

    async fn start() -> (String, tempfile::TempDir) {
        let (url, dir, _) = start_app().await;
        (url, dir)
    }

    /// The session cookie a login answer sets, ready to send back
    fn session_cookie(r: &reqwest::Response) -> String {
        let set = r.headers()[reqwest::header::SET_COOKIE].to_str().unwrap();
        set.split(';').next().unwrap().to_string()
    }

    /// No account: open as before, and the history records what was done, with no user
    #[tokio::test]
    async fn without_accounts_everything_is_open_and_recorded() {
        let (url, dir) = start().await;
        let c = client();
        let me: Value = c.get(format!("{url}/api/me")).send().await.unwrap().json().await.unwrap();
        assert_eq!(me, json!({ "accounts": false, "user": null, "admin": true, "historyDays": 14, "canCreateFirst": true, "needsSetupCode": false }));
        let r = c
            .post(format!("{url}/api/displays"))
            .json(&json!({ "name": "lobby", "host": "192.0.2.1", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let history = crate::history::read(&crate::history::path(&dir.path().join("config.json")), None, 10).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].user, None);
        assert_eq!(history[0].display.as_deref(), Some("lobby"));
        assert_eq!(history[0].action, "Added a display to emdx");
        // Reads are not recorded
        c.get(format!("{url}/api/displays")).send().await.unwrap();
        assert_eq!(crate::history::read(&crate::history::path(&dir.path().join("config.json")), None, 10).unwrap().len(), 1);
    }

    /// With an account: nothing without a login; then who did what is recorded, never
    /// the PIN; logging out ends the session
    #[tokio::test]
    async fn with_accounts_a_login_is_needed_and_who_did_what_is_kept() {
        let (url, dir) = start().await;
        let config = dir.path().join("config.json");
        let mut accounts = crate::accounts::Accounts::default();
        accounts.add("alice", "correct horse", false).unwrap();
        accounts.save(&crate::accounts::path(&config)).unwrap();
        let c = client();

        let r = c.get(format!("{url}/api/displays")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r.json::<Value>().await.unwrap()["reason"], "login");
        // What the login page needs stays open
        let me: Value = c.get(format!("{url}/api/me")).send().await.unwrap().json().await.unwrap();
        assert_eq!(me, json!({ "accounts": true, "user": null, "admin": false, "historyDays": 14, "canCreateFirst": false, "needsSetupCode": false }));
        assert!(c.get(format!("{url}/")).send().await.unwrap().status().is_success());

        let r = c
            .post(format!("{url}/api/login"))
            .json(&json!({ "user": "alice", "password": "wrong horse" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = c
            .post(format!("{url}/api/login"))
            .json(&json!({ "user": "alice", "password": "correct horse" }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let set = r.headers()[reqwest::header::SET_COOKIE].to_str().unwrap().to_string();
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"), "{set}");
        let cookie = session_cookie(&r);

        let me: Value = c.get(format!("{url}/api/me")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
        assert_eq!(me["user"], "alice");
        let r = c
            .post(format!("{url}/api/displays"))
            .header("cookie", &cookie)
            .json(&json!({ "name": "lobby", "host": "192.0.2.1", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        // A refused change is recorded too, with why
        let r = c
            .post(format!("{url}/api/displays"))
            .header("cookie", &cookie)
            .json(&json!({ "name": "bad name!", "host": "192.0.2.2", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let h: Value = c
            .get(format!("{url}/api/history"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let entries = h["entries"].as_array().unwrap();
        let actions: Vec<_> = entries.iter().map(|e| e["action"].as_str().unwrap()).collect();
        assert_eq!(
            actions,
            [
                "Added a display to emdx",
                "Added a display to emdx",
                "Logged in",
                "Login failed (wrong user name or password)",
            ]
        );
        assert!(entries.iter().all(|e| e["user"] == "alice"));
        assert_eq!(entries[0]["ok"], false);
        assert!(entries[0]["error"].as_str().is_some());
        assert_eq!(entries[1]["ok"], true);
        assert_eq!(entries[1]["details"]["host"], "192.0.2.1");
        assert!(!h.to_string().contains("123456"), "never the PIN");

        let r = c.post(format!("{url}/api/logout")).header("cookie", &cookie).send().await.unwrap();
        assert!(r.status().is_success());
        let r = c.get(format!("{url}/api/displays")).header("cookie", &cookie).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    async fn login(url: &str, user: &str, password: &str) -> String {
        let r = client()
            .post(format!("{url}/api/login"))
            .json(&json!({ "user": user, "password": password }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{user} logs in");
        session_cookie(&r)
    }

    /// Only an admin changes the history retention (two weeks by default); everyone
    /// may while there are no accounts
    #[tokio::test]
    async fn the_admin_panel_is_for_admins() {
        let (url, dir) = start().await;
        let c = client();
        let get = |cookie: Option<String>| {
            let mut r = c.get(format!("{url}/api/admin/settings"));
            if let Some(cookie) = cookie {
                r = r.header("cookie", cookie);
            }
            r.send()
        };
        // No accounts: open, like everything else
        let r = get(None).await.unwrap();
        assert!(r.status().is_success());
        assert_eq!(r.json::<Value>().await.unwrap()["historyDays"], 14);

        let config = dir.path().join("config.json");
        let mut accounts = crate::accounts::Accounts::default();
        accounts.add("alice", "correct horse", false).unwrap(); // first: admin
        accounts.add("bob", "battery staple", false).unwrap();
        accounts.save(&crate::accounts::path(&config)).unwrap();
        let alice = login(&url, "alice", "correct horse").await;
        let bob = login(&url, "bob", "battery staple").await;

        let me: Value = c.get(format!("{url}/api/me")).header("cookie", &bob).send().await.unwrap().json().await.unwrap();
        assert_eq!(me["admin"], false);
        assert_eq!(get(Some(bob.clone())).await.unwrap().status(), StatusCode::FORBIDDEN);
        let r = c
            .put(format!("{url}/api/admin/settings"))
            .header("cookie", &bob)
            .json(&json!({ "historyDays": 30 }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let panel: Value = get(Some(alice.clone())).await.unwrap().json().await.unwrap();
        assert_eq!(panel["historyDays"], 14);
        assert_eq!(panel["accounts"].as_array().unwrap().len(), 2);
        let put = |days: u32| {
            c.put(format!("{url}/api/admin/settings"))
                .header("cookie", &alice)
                .json(&json!({ "historyDays": days }))
                .send()
        };
        assert!(put(30).await.unwrap().status().is_success());
        assert_eq!(put(0).await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(put(366).await.unwrap().status(), StatusCode::BAD_REQUEST);
        let panel: Value = get(Some(alice.clone())).await.unwrap().json().await.unwrap();
        assert_eq!(panel["historyDays"], 30);

        let history = crate::history::read(&crate::history::path(&config), None, 20).unwrap();
        let changed: Vec<_> = history
            .iter()
            .filter(|e| e.action == "Changed the web interface's settings")
            .map(|e| (e.user.as_deref(), e.ok))
            .collect();
        assert_eq!(
            changed,
            [(Some("alice"), false), (Some("alice"), false), (Some("alice"), true), (Some("bob"), false)]
        );
    }

    /// The page's invitation creates the first account, an admin, logged in at once;
    /// once one exists it is refused
    #[tokio::test]
    async fn the_first_account_can_be_created_from_the_page_only() {
        let (url, dir) = start().await;
        let c = client();
        let create = |user: &str, password: &str| {
            c.post(format!("{url}/api/admin/first-account"))
                .json(&json!({ "user": user, "password": password }))
                .send()
        };
        // Forwarded through a proxy: not treated as direct from this computer, so the
        // setup code is needed
        let me: Value = c
            .get(format!("{url}/api/me"))
            .header("x-forwarded-for", "198.51.100.7")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!((&me["canCreateFirst"], &me["needsSetupCode"]), (&json!(true), &json!(true)));
        for code in [json!(null), json!(""), json!("ABCDE-12346")] {
            let r = c
                .post(format!("{url}/api/admin/first-account"))
                .header("x-forwarded-for", "198.51.100.7")
                .json(&json!({ "user": "mallory", "password": "correct horse", "setupCode": code }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{code}");
        }
        assert_eq!(create("alice", "short").await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(create("bad name!", "long enough").await.unwrap().status(), StatusCode::BAD_REQUEST);
        let r = create("alice", "correct horse").await.unwrap();
        assert!(r.status().is_success());
        let cookie = session_cookie(&r);
        let me: Value = c.get(format!("{url}/api/me")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
        assert_eq!((me["user"].as_str(), me["admin"].as_bool()), (Some("alice"), Some(true)));
        // Now a login is needed, and no other "first" account can be made
        assert_eq!(c.get(format!("{url}/api/displays")).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(create("mallory", "correct horse").await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let r = c
            .post(format!("{url}/api/admin/first-account"))
            .header("cookie", &cookie)
            .json(&json!({ "user": "bob", "password": "battery staple" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let accounts = crate::accounts::Accounts::load(&crate::accounts::path(&dir.path().join("config.json"))).unwrap();
        assert_eq!(accounts.users.keys().collect::<Vec<_>>(), ["alice"]);
        let history = crate::history::read(&crate::history::path(&dir.path().join("config.json")), None, 10).unwrap();
        assert_eq!(history[1].action, "Created the first account (admin)");
    }

    /// From another computer, the setup code printed at start creates the first account,
    /// and only the first
    #[tokio::test]
    async fn the_setup_code_creates_the_first_account_from_elsewhere() {
        let (url, _dir) = start().await;
        let c = client();
        let create = |user: &str, code: &str| {
            c.post(format!("{url}/api/admin/first-account"))
                .header("x-forwarded-for", "198.51.100.7")
                .json(&json!({ "user": user, "password": "correct horse", "setupCode": code }))
                .send()
        };
        // As typed by a person
        let r = create("alice", " abcde12345 ").await.unwrap();
        assert!(r.status().is_success());
        let cookie = session_cookie(&r);
        let me: Value = c.get(format!("{url}/api/me")).header("cookie", &cookie).send().await.unwrap().json().await.unwrap();
        assert_eq!((me["user"].as_str(), me["admin"].as_bool()), (Some("alice"), Some(true)));
        assert_eq!((&me["canCreateFirst"], &me["needsSetupCode"]), (&json!(false), &json!(false)));
        assert_eq!(create("mallory", "ABCDE-12345").await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn setup_codes_are_random_and_readable() {
        let (a, b) = (new_setup_code(), new_setup_code());
        assert_ne!(a, b);
        assert_eq!((a.len(), a.find('-')), (11, Some(5)));
        assert!(a.chars().all(|c| c == '-' || c.is_ascii_digit() || c.is_ascii_uppercase()));
    }

    /// Regular users work with the saved displays; admins also manage them, the
    /// history and the accounts (from the admin panel)
    #[tokio::test]
    async fn regular_users_use_displays_and_admins_manage() {
        let (url, dir) = start().await;
        let config = dir.path().join("config.json");
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "lobby", "host": "192.0.2.1", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let mut accounts = crate::accounts::Accounts::default();
        accounts.add("alice", "correct horse", false).unwrap(); // first: admin
        accounts.save(&crate::accounts::path(&config)).unwrap();
        let alice = login(&url, "alice", "correct horse").await;

        // The admin adds a regular user from the admin panel
        let r = c
            .post(format!("{url}/api/admin/accounts"))
            .header("cookie", &alice)
            .json(&json!({ "user": "bob", "password": "battery staple", "admin": false }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let bob = login(&url, "bob", "battery staple").await;

        // Bob: no managing displays, no history, no admin panel
        for (method, path) in [
            (reqwest::Method::POST, "/api/displays"),
            (reqwest::Method::DELETE, "/api/displays/lobby"),
            (reqwest::Method::GET, "/api/history"),
            (reqwest::Method::GET, "/api/admin/settings"),
            (reqwest::Method::POST, "/api/admin/accounts"),
        ] {
            let r = c
                .request(method.clone(), format!("{url}{path}"))
                .header("cookie", &bob)
                .json(&json!({}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }
        // ...but the saved displays are his to use (here: refused for its own reason)
        let r = c.get(format!("{url}/api/displays")).header("cookie", &bob).send().await.unwrap();
        assert!(r.status().is_success());
        let r = c.post(format!("{url}/api/displays/lobby/wake")).header("cookie", &bob).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "no MAC saved, not forbidden");

        // Roles and passwords, with the same rule as `emdx users`: always an admin
        let patch = |cookie: &str, who: &str, body: Value| {
            c.patch(format!("{url}/api/admin/accounts/{who}"))
                .header("cookie", cookie.to_string())
                .json(&body)
                .send()
        };
        assert_eq!(patch(&alice, "alice", json!({ "admin": false })).await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert!(patch(&alice, "bob", json!({ "admin": true })).await.unwrap().status().is_success());
        let me: Value = c.get(format!("{url}/api/me")).header("cookie", &bob).send().await.unwrap().json().await.unwrap();
        assert_eq!(me["admin"], true, "promoted at once");
        assert!(patch(&alice, "bob", json!({ "admin": false, "password": "new password!" })).await.unwrap().status().is_success());
        // A new password ends his session
        let r = c.get(format!("{url}/api/displays")).header("cookie", &bob).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = c.delete(format!("{url}/api/admin/accounts/bob")).header("cookie", &alice).send().await.unwrap();
        assert!(r.status().is_success());
        let accounts = crate::accounts::Accounts::load(&crate::accounts::path(&config)).unwrap();
        assert_eq!(accounts.users.keys().collect::<Vec<_>>(), ["alice"]);

        let history = crate::history::read(&crate::history::path(&config), None, 50).unwrap();
        let text = serde_json::to_string(&history).unwrap();
        assert!(!text.contains("battery staple") && !text.contains("new password!"), "no password kept");
        assert!(history.iter().any(|e| e.user.as_deref() == Some("bob") && !e.ok && e.action == "Removed it from emdx"));
        assert!(history.iter().any(|e| e.action == "Changed an account" && e.details.as_ref().is_some_and(|d| d["account"] == "bob")));
    }

    /// Who may call a route once accounts exist
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Access {
        /// Anyone: what the login page needs
        Open,
        /// Any logged-in account
        Login,
        /// Admins only
        Admin,
    }

    /// Every route of the server, and who may call it. A route missing here fails
    /// [`every_route_is_protected`]: a new one needs a decision.
    /// `(method, path, access, called as an admin)`: routes with side effects outside
    /// the test (a Bluetooth or Wi-Fi scan, a network search) aren't called as admin.
    const ROUTES: &[(&str, &str, Access, bool)] = {
        use Access::*;
        &[
            ("GET", "/", Open, true),
            ("GET", "/admin", Open, true),
            ("GET", "/app.js", Open, true),
            ("GET", "/style.css", Open, true),
            ("GET", "/api/me", Open, true),
            ("GET", "/api/features", Open, true),
            ("POST", "/api/login", Open, true),
            ("POST", "/api/logout", Login, true),
            ("GET", "/api/displays", Login, true),
            ("POST", "/api/displays", Admin, true),
            ("PATCH", "/api/displays/{name}", Admin, true),
            ("DELETE", "/api/displays/{name}", Admin, true),
            ("POST", "/api/displays/{name}/default", Admin, true),
            ("GET", "/api/displays/{name}/status", Login, true),
            ("PUT", "/api/displays/{name}/settings", Login, true),
            ("POST", "/api/displays/{name}/wake", Login, true),
            ("POST", "/api/displays/{name}/sleep", Login, true),
            ("POST", "/api/displays/{name}/image", Login, true),
            ("POST", "/api/displays/{name}/slideshow", Login, true),
            ("GET", "/api/displays/{name}/slideshow/saved", Login, true),
            ("PUT", "/api/displays/{name}/slideshow/saved", Login, true),
            ("GET", "/api/displays/{name}/slideshow/image/{id}", Login, true),
            ("POST", "/api/displays/{name}/slideshow/send", Login, true),
            ("POST", "/api/displays/{name}/schedule", Login, true),
            ("POST", "/api/displays/{name}/identify", Login, true),
            ("POST", "/api/displays/{name}/refresh-now", Login, true),
            ("POST", "/api/displays/{name}/empty-storage", Login, true),
            ("POST", "/api/displays/{name}/pairing-mode", Admin, true),
            ("POST", "/api/displays/{name}/change-pin", Login, true),
            ("GET", "/api/displays/{name}/thumbnail", Login, true),
            ("POST", "/api/displays/{name}/thumbnail", Login, true),
            ("GET", "/api/displays/{name}/thumbnail/image", Login, true),
            // The command line's note of what it sent: a session or the server's key
            ("POST", "/api/displays/{name}/sent", Login, true),
            ("GET", "/api/displays/{name}/sent/image", Login, true),
            ("POST", "/api/displays/{name}/reset", Login, true),
            ("POST", "/api/displays/{name}/forget", Admin, true),
            ("POST", "/api/displays/{name}/poe-plus-setup", Admin, true),
            ("GET", "/api/discover", Admin, false),
            ("GET", "/api/wifi", Admin, true),
            ("POST", "/api/wifi/scan", Admin, false),
            ("GET", "/api/events", Login, true),
            ("GET", "/api/history", Admin, true),
            ("GET", "/api/admin/settings", Admin, true),
            ("PUT", "/api/admin/settings", Admin, true),
            ("POST", "/api/admin/first-account", Admin, true),
            ("POST", "/api/admin/accounts", Admin, true),
            ("PATCH", "/api/admin/accounts/{name}", Admin, true),
            ("DELETE", "/api/admin/accounts/{name}", Admin, true),
            ("GET", "/api/ble/scan", Admin, false),
            ("POST", "/api/ble/provision", Admin, true),
        ]
    };

    /// The route paths `router` declares, read from this file
    fn declared_paths() -> std::collections::BTreeSet<String> {
        // As checked out: CRLF line endings on Windows unless .gitattributes applied
        let source = include_str!("serve.rs").replace("\r\n", "\n");
        let start = source.find("fn router(app: App) -> Router {").unwrap();
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        body.split('"')
            .skip(1)
            .step_by(2)
            .filter(|s| s.starts_with('/'))
            .map(str::to_string)
            .collect()
    }

    /// Once accounts exist, every route answers as its [`ROUTES`] entry says: 401
    /// without a session (unless open), 403 for a regular user on an admin route,
    /// never refused otherwise; and no route escapes the table.
    #[tokio::test]
    async fn every_route_is_protected() {
        let listed: std::collections::BTreeSet<String> =
            ROUTES.iter().map(|(_, p, _, _)| p.to_string()).collect();
        assert_eq!(
            declared_paths(),
            listed,
            "every route of `router` needs an entry in ROUTES (left: declared, right: listed)"
        );

        let (url, dir) = start().await;
        let config = dir.path().join("config.json");
        let mut accounts = crate::accounts::Accounts::default();
        accounts.add("alice", "correct horse", true).unwrap();
        accounts.add("bob", "battery staple", false).unwrap();
        accounts.save(&crate::accounts::path(&config)).unwrap();
        let admin = login(&url, "alice", "correct horse").await;
        let regular = login(&url, "bob", "battery staple").await;
        let c = client();
        let call = |method: &str, path: &str, cookie: Option<&str>| {
            // An unknown display and account: nothing reaches a real one
            let path = path.replace("{name}", "nobody").replace("{id}", "1");
            let mut r = c
                .request(method.parse().unwrap(), format!("{url}{path}"))
                .header("content-type", "application/json")
                .body("{}");
            if let Some(cookie) = cookie {
                r = r.header("cookie", cookie);
            }
            r.send()
        };
        let refused = |s: StatusCode| s == StatusCode::UNAUTHORIZED || s == StatusCode::FORBIDDEN;
        for &(method, path, access, call_as_admin) in ROUTES {
            let anonymous = call(method, path, None).await.unwrap().status();
            match access {
                Access::Open => assert!(!refused(anonymous), "{method} {path}: {anonymous}"),
                _ => assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "{method} {path} without a session"),
            }
            if path == "/api/logout" {
                continue; // it would end the sessions used below
            }
            let as_regular = call(method, path, Some(&regular)).await.unwrap().status();
            match access {
                Access::Admin => assert_eq!(as_regular, StatusCode::FORBIDDEN, "{method} {path} as a regular user"),
                _ => assert!(!refused(as_regular), "{method} {path} as a regular user: {as_regular}"),
            }
            if call_as_admin {
                let as_admin = call(method, path, Some(&admin)).await.unwrap().status();
                assert!(!refused(as_admin), "{method} {path} as an admin: {as_admin}");
            }
        }
    }

    /// Logging in can't fill the server's memory or history, and guesses sent at the
    /// same time are counted before they are checked
    #[tokio::test]
    async fn logins_are_bounded_and_guesses_counted_up_front() {
        let (url, dir) = start().await;
        let config = dir.path().join("config.json");
        let mut accounts = crate::accounts::Accounts::default();
        accounts.add("alice", "correct horse", true).unwrap();
        accounts.save(&crate::accounts::path(&config)).unwrap();
        let c = client();
        let login = |user: String, password: &'static str| {
            c.post(format!("{url}/api/login"))
                .json(&json!({ "user": user, "password": password }))
                .send()
        };
        // A huge request: refused before it is read. Windows resets a connection
        // closed with unread data, which can abort the upload before the client
        // reads the 413: refused all the same.
        match login("u".repeat(1_000_000), "x").await {
            Ok(r) => assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE),
            Err(e) if cfg!(windows) && e.is_request() => {}
            Err(e) => panic!("{e}"),
        }
        // Not a possible name: refused, and nothing recorded
        let r = login("not a name!".into(), "whatever").await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert!(crate::history::read(&crate::history::path(&config), None, 10).unwrap().is_empty());

        // Ten wrong passwords at once: only five are checked, the others refused
        let attempts: Vec<_> = (0..10).map(|_| login("alice".into(), "wrong horse")).collect();
        let statuses: Vec<StatusCode> = futures_join(attempts).await;
        let refused = statuses.iter().filter(|s| **s == StatusCode::TOO_MANY_REQUESTS).count();
        assert!(refused >= 5, "{statuses:?}");
        // ...and even the right password waits now, without flooding the history
        let r = login("alice".into(), "correct horse").await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        let entries = crate::history::read(&crate::history::path(&config), None, 50).unwrap();
        let refused_entries = entries
            .iter()
            .filter(|e| e.action == "Login refused (too many wrong passwords)")
            .count();
        assert_eq!(refused_entries, 1, "only the start of the lockout is recorded");
    }

    /// Run requests at the same time; their status codes, in order
    async fn futures_join<F>(requests: Vec<F>) -> Vec<StatusCode>
    where
        F: std::future::Future<Output = reqwest::Result<reqwest::Response>> + Send + 'static,
    {
        let handles: Vec<_> = requests.into_iter().map(tokio::spawn).collect();
        let mut out = Vec::new();
        for h in handles {
            out.push(h.await.unwrap().unwrap().status());
        }
        out
    }

    /// Without accounts too: no API for an unexpected host name (DNS rebinding), and
    /// no change from another site or without emdx's own header
    #[tokio::test]
    async fn other_sites_and_other_names_are_refused() {
        let (url, _dir) = start().await;
        let plain = reqwest::Client::new();
        let add = json!({ "name": "lobby", "host": "192.0.2.1", "pin": "123456", "verify": false });
        // A page that pointed its own name at this computer
        let r = plain.get(format!("{url}/api/displays")).header("host", "evil.example").send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // The page itself still loads (nothing in it is private)
        let r = plain.get(format!("{url}/")).header("host", "evil.example").send().await.unwrap();
        assert!(r.status().is_success());
        // A change without the header (a plain form from another site can't add it)
        let r = plain.post(format!("{url}/api/displays")).json(&add).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // From another origin, or flagged cross-site by the browser
        let r = client().post(format!("{url}/api/displays")).header("origin", "http://evil.example").json(&add).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = client().post(format!("{url}/api/displays")).header("sec-fetch-site", "cross-site").json(&add).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // emdx's own page: same origin, with the header
        let origin = url.clone();
        let r = client().post(format!("{url}/api/displays")).header("origin", origin).json(&add).send().await.unwrap();
        assert!(r.status().is_success());
    }

    /// The page can't switch the login off by removing the last account, and the
    /// admin route doesn't create the first one (only the invitation, locally)
    #[tokio::test]
    async fn the_last_account_stays_and_the_first_comes_from_the_invitation() {
        let (url, dir) = start().await;
        let c = client();
        let r = c
            .post(format!("{url}/api/admin/accounts"))
            .json(&json!({ "user": "mallory", "password": "long enough", "admin": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "no account yet: not through here");
        let r = c
            .post(format!("{url}/api/admin/first-account"))
            .json(&json!({ "user": "alice", "password": "correct horse" }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "from this computer");
        let alice = session_cookie(&r);
        let r = c.delete(format!("{url}/api/admin/accounts/alice")).header("cookie", &alice).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let accounts = crate::accounts::Accounts::load(&crate::accounts::path(&dir.path().join("config.json"))).unwrap();
        assert_eq!(accounts.users.len(), 1, "still there");
    }

    /// The command line's note of what it sent carries the server's key, not a session
    #[tokio::test]
    async fn the_command_line_needs_the_key_once_accounts_exist() {
        let (url, dir) = start().await;
        let config = dir.path().join("config.json");
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "lobby", "host": "192.0.2.1", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let mut accounts = crate::accounts::Accounts::default();
        accounts.add("alice", "correct horse", false).unwrap();
        accounts.save(&crate::accounts::path(&config)).unwrap();
        let image = imaging::encode_jpeg_rgb(&image::RgbImage::new(8, 8), 80).unwrap();
        let send = |key: Option<&str>| {
            let mut r = c
                .post(format!("{url}/api/displays/lobby/sent"))
                .header("content-type", "image/jpeg")
                .body(image.clone());
            if let Some(key) = key {
                r = r.header(CLI_KEY_HEADER, key);
            }
            r.send()
        };
        assert_eq!(send(None).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(send(Some("wrong")).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert!(send(Some("test-key")).await.unwrap().status().is_success());
    }

    /// An image sent from the command line is announced to open pages and served as a
    /// small preview until the display's own thumbnail comes
    #[tokio::test]
    async fn an_image_sent_elsewhere_is_shown_at_once() {
        let (url, _dir, app) = start_app().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "lobby", "host": "192.0.2.1", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let mut events = app.events.subscribe();
        let big = image::RgbImage::from_pixel(2560, 1440, image::Rgb([200, 30, 30]));
        let jpeg = emdx_controller::imaging::encode_jpeg_rgb(&big, 90).unwrap();
        let r = c
            .post(format!("{url}/api/displays/lobby/sent"))
            .header("content-type", "text/plain")
            .body(jpeg.clone())
            .send()
            .await
            .unwrap();
        // Not an image type: refused (a web page could send that without asking)
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = c
            .post(format!("{url}/api/displays/lobby/sent"))
            .header("content-type", "image/jpeg")
            .body(jpeg)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let event = loop {
            let e = events.recv().await.unwrap();
            if e["type"] == "sent" {
                break e;
            }
        };
        assert_eq!((event["display"].as_str(), event["id"].as_u64()), (Some("lobby"), Some(1)));
        let preview = c
            .get(format!("{url}/api/displays/lobby/sent/image"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        // A small copy, not the full image
        let (w, h) = emdx_controller::imaging::dimensions(&preview).unwrap();
        assert!(w <= 900 && h <= 900, "{w}x{h}");
        // Only for saved displays
        let r = c
            .post(format!("{url}/api/displays/nobody/sent"))
            .header("content-type", "image/jpeg")
            .body(vec![1, 2, 3])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// Also hands back the server's state, to hold a display's lock in a test
    async fn start_app() -> (String, tempfile::TempDir, App) {
        emdx_controller::cms::listen_on_loopback_only();
        let dir = tempfile::tempdir().unwrap();
        let thumb_dir = dir.path().join("thumbnails");
        let app = App {
            config_path: dir.path().join("config.json"),
            locks: Arc::default(),
            thumb_dir: thumb_dir.clone(),
            callback: Arc::new(Callback::of(
                &Endpoint::start("127.0.0.1", 0, thumb_dir).await.unwrap(),
            )),
            gallery: Gallery::default(),
            serials: Arc::default(),
            portraits: Arc::default(),
            events: tokio::sync::broadcast::channel(16).0,
            sent: Arc::default(),
            wifi: Arc::default(),
            removed: tokio::sync::broadcast::channel(16).0,
            sessions: Arc::default(),
            cli_key: "test-key".into(),
            setup_code: "ABCDE-12345".into(),
            allowed_hosts: Arc::new(access::allowed_hosts(&[])),
            secure_cookie: false,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = app.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(served).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        (url, dir, app)
    }

    #[tokio::test]
    async fn removing_a_display_stops_the_requests_still_trying_to_reach_it() {
        let (url, _dir, app) = start_app().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "busy", "host": "192.0.2.7", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        // Something else holds its session: a status read waits for it
        let held = app.lock(&app.target("busy").ok().unwrap()).await;
        let waiting = tokio::spawn({
            let (c, url) = (c.clone(), url.clone());
            async move {
                c.get(format!("{url}/api/displays/busy/status"))
                    .send()
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "still waiting for the display");

        let started = std::time::Instant::now();
        let r = c
            .delete(format!("{url}/api/displays/busy"))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.status());
        let stopped = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the waiting request stops")
            .unwrap()
            .unwrap();
        assert_eq!(stopped.status(), StatusCode::GONE);
        let body: Value = stopped.json().await.unwrap();
        assert_eq!(body["reason"], "removed");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(held);
    }

    #[tokio::test]
    async fn pins_that_are_not_six_digits_are_refused() {
        let (url, _dir) = start().await;
        let c = client();
        let add = |pin: &str| json!({ "name": "lobby", "host": "192.0.2.1", "pin": pin, "verify": false });
        for bad in ["éa", "12345", "abcdef"] {
            let r = c
                .post(format!("{url}/api/displays"))
                .json(&add(bad))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad:?}");
        }
        let r = c
            .post(format!("{url}/api/displays"))
            .json(&add("123456"))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let r = c
            .patch(format!("{url}/api/displays/lobby"))
            .json(&json!({ "pin": "éa" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // The list still loads (and shows the saved PIN masked)
        let list: Value = c
            .get(format!("{url}/api/displays"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list[0]["pin"], "1****6");
    }

    #[tokio::test]
    async fn learned_state_follows_renames_and_goes_with_removals() {
        let (url, _dir, app) = start_app().await;
        let c = client();
        let add = |name: &str| json!({ "name": name, "host": "192.0.2.1", "pin": "123456", "verify": false });
        c.post(format!("{url}/api/displays"))
            .json(&add("lobby"))
            .send()
            .await
            .unwrap();
        app.remember_serial("lobby", "SN-OLD");
        app.remember_portrait("lobby", true);

        // Renamed: still the same panel
        c.patch(format!("{url}/api/displays/lobby"))
            .json(&json!({ "rename": "hall" }))
            .send()
            .await
            .unwrap();
        assert_eq!(app.serial_of("hall").as_deref(), Some("SN-OLD"));
        assert!(app.serial_of("lobby").is_none());

        // Removed, then another panel saved under the old name: nothing carried over
        c.delete(format!("{url}/api/displays/hall"))
            .send()
            .await
            .unwrap();
        c.post(format!("{url}/api/displays"))
            .json(&add("hall"))
            .send()
            .await
            .unwrap();
        assert!(app.serial_of("hall").is_none());
        assert!(app.display_with_serial("SN-OLD").is_none());
    }

    #[tokio::test]
    async fn api_answers_are_never_cached() {
        let (url, _dir) = start().await;
        let c = client();
        for r in [
            c.get(format!("{url}/api/displays")).send().await.unwrap(),
            c.get(format!("{url}/api/displays/nope/status"))
                .send()
                .await
                .unwrap(),
        ] {
            assert_eq!(
                r.headers()[header::CACHE_CONTROL],
                "no-store",
                "{}",
                r.url()
            );
        }
    }

    #[test]
    fn finds_the_display_a_request_is_for() {
        assert_eq!(
            display_of_request("/api/displays/lobby/status"),
            Some("lobby")
        );
        assert_eq!(
            display_of_request("/api/displays/lobby/thumbnail/image"),
            Some("lobby")
        );
        assert_eq!(
            display_of_request("/api/displays/lobby"),
            None,
            "the entry itself"
        );
        assert_eq!(display_of_request("/api/displays"), None);
        assert_eq!(display_of_request("/api/wifi"), None);
    }

    #[test]
    fn a_stale_thumbnail_does_not_answer_the_next_request() {
        let gallery = Gallery::default();
        let upload = |serial: &str| thumbnail::Upload {
            device_id: serial.to_string(),
            ..Default::default()
        };
        assert_eq!(gallery.seen(), 0);
        gallery.record(upload("SN1"));
        let since = gallery.seen();
        gallery.record(upload("SN2"));
        // Something newer arrived, and it is attributed to the panel that sent it
        assert_eq!(gallery.newest_since(since).unwrap().device_id, "SN2");
        assert_eq!(
            gallery.uploaded_by("SN2", Some(since)).unwrap().device_id,
            "SN2"
        );
        assert!(
            gallery.uploaded_by("SN1", Some(since)).is_none(),
            "SN1 sent nothing new"
        );
        assert!(gallery.uploaded_by("nope", None).is_none());
        // Without a "since", whatever is on record is good enough
        assert_eq!(gallery.uploaded_by("SN1", None).unwrap().device_id, "SN1");
        // A sole upload can be used when nothing identifies the panel
        let one = Gallery::default();
        one.record(upload("SN1"));
        assert_eq!(one.sole().unwrap().device_id, "SN1");
        assert!(gallery.sole().is_none(), "two panels have uploaded");
    }

    #[tokio::test]
    async fn thumbnails_are_asked_for_and_served_back() {
        let (url, dir) = start().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(
                &json!({ "name": "lobby", "host": "192.0.2.10", "pin": "123456", "verify": false }),
            )
            .send()
            .await
            .unwrap();

        let r = c
            .get(format!("{url}/api/displays/lobby/thumbnail"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "nothing received yet");
        assert_eq!(
            c.get(format!("{url}/api/displays/nope/thumbnail"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );

        // A thumbnail already on disk is served, and nothing outside that folder is
        std::fs::create_dir_all(dir.path().join("thumbnails/SN123")).unwrap();
        std::fs::write(
            dir.path().join("thumbnails/SN123/thumbnail_x.jpg"),
            b"jpeg-bytes",
        )
        .unwrap();
        let r = c
            .get(format!(
                "{url}/api/displays/lobby/thumbnail/image?file=SN123/thumbnail_x.jpg"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-type"], "image/jpeg");
        assert_eq!(r.text().await.unwrap(), "jpeg-bytes");
        for bad in [
            "../config.json",
            "SN123/../../config.json",
            "SN123",
            "SN123/other.png",
            "..%2F..",
        ] {
            let r = c
                .get(format!(
                    "{url}/api/displays/lobby/thumbnail/image?file={bad}"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{bad}");
        }
        assert_eq!(
            c.get(format!("{url}/api/displays/lobby/thumbnail/image"))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }

    #[tokio::test]
    async fn serves_the_ui() {
        let (url, _dir) = start().await;
        let page = reqwest::get(format!("{url}/")).await.unwrap();
        assert_eq!(page.status(), 200);
        assert!(page.text().await.unwrap().contains("/app.js"));
        let js = reqwest::get(format!("{url}/app.js")).await.unwrap();
        assert!(js.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript"));
        // The admin panel is a page of its own address (the same page, shown as the panel)
        let admin = reqwest::get(format!("{url}/admin")).await.unwrap();
        assert_eq!(admin.status(), 200);
        assert!(admin.text().await.unwrap().contains("id=\"admin-page\""));
        assert_eq!(reqwest::get(format!("{url}/elsewhere")).await.unwrap().status(), 404);
    }

    #[tokio::test]
    async fn manages_saved_displays_in_the_cli_config() {
        let (url, dir) = start().await;
        let c = client();
        let add = |name: &str| {
            c.post(format!("{url}/api/displays"))
                .json(
                    &json!({ "name": name, "host": "192.0.2.10", "pin": "123456",
                               "mac": "AA:BB:CC:DD:EE:FF", "verify": false }),
                )
                .send()
        };
        assert_eq!(add("lobby").await.unwrap().status(), 200);
        assert_eq!(add("hall").await.unwrap().status(), 200);
        assert_eq!(add("lobby").await.unwrap().status(), 400, "duplicate");
        assert_eq!(add("bad name").await.unwrap().status(), 400, "invalid name");

        let list: Value = c
            .get(format!("{url}/api/displays"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.as_array().unwrap().len(), 2);
        assert_eq!(list[1]["name"], "lobby");
        assert_eq!(
            list[1]["default"], true,
            "the first saved display is the default"
        );
        assert_eq!(list[1]["pin"], "1****6", "PINs are masked");

        let r = c
            .patch(format!("{url}/api/displays/lobby"))
            .json(&json!({ "rename": "entrance", "host": "192.0.2.11" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(
            c.post(format!("{url}/api/displays/hall/default"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            c.delete(format!("{url}/api/displays/entrance"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            c.delete(format!("{url}/api/displays/entrance"))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );

        // Same file the CLI reads
        let cfg = config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(cfg.names(), ["hall"]);
        assert_eq!(cfg.default_name(), Some("hall"));
    }

    #[tokio::test]
    async fn forget_keeps_a_display_it_cannot_reach() {
        let (url, dir) = start().await;
        let c = client();
        // Nothing listens on MDC there: the connection is refused at once
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "gone", "host": "127.0.0.1", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let r = c
            .post(format!("{url}/api/displays/gone/forget"))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_server_error(), "{}", r.status());
        let cfg = config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(
            cfg.names(),
            ["gone"],
            "not removed when the display wasn't changed"
        );
        // "Remove from emdx anyway" is the plain delete
        assert_eq!(
            c.delete(format!("{url}/api/displays/gone"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }

    #[tokio::test]
    async fn saved_slideshows_round_trip() {
        let (url, dir) = start().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "d", "host": "192.0.2.10", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let empty: Value = c
            .get(format!("{url}/api/displays/d/slideshow/saved"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(empty["images"], json!([]));
        let r = c
            .post(format!("{url}/api/displays/d/slideshow/send"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "nothing to send yet");

        let png = || {
            let mut out = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(4, 4)
                .write_to(&mut out, image::ImageFormat::Png)
                .unwrap();
            reqwest::multipart::Part::bytes(out.into_inner()).file_name("a.png")
        };
        let form = reqwest::multipart::Form::new()
            .text("name", "Menu")
            .text("interval", "90")
            .part("slide", png())
            .part("slide", png());
        let saved: Value = c
            .put(format!("{url}/api/displays/d/slideshow/saved"))
            .multipart(form)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            (saved["name"].as_str(), saved["interval"].as_u64()),
            (Some("Menu"), Some(90))
        );
        let ids: Vec<String> = saved["images"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(dir.path().join("slideshows/d/slideshow.json").is_file());

        // Reorder by id, the image is served, and it reads back the same
        let form = reqwest::multipart::Form::new()
            .text("name", "Menu")
            .text("interval", "90")
            .text("slide", format!("id:{}", ids[1]))
            .text("slide", format!("id:{}", ids[0]));
        let again: Value = c
            .put(format!("{url}/api/displays/d/slideshow/saved"))
            .multipart(form)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(again["images"][0]["id"], ids[1]);
        let img = c
            .get(format!(
                "{url}{}",
                again["images"][0]["url"].as_str().unwrap()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(img.headers()["content-type"], "image/jpeg");
        let read: Value = c
            .get(format!("{url}/api/displays/d/slideshow/saved"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(read, again);

        // Bad input is refused, the saved one is kept
        let form = reqwest::multipart::Form::new()
            .text("interval", "4")
            .part("slide", png());
        let r = c
            .put(format!("{url}/api/displays/d/slideshow/saved"))
            .multipart(form)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        let r = c
            .get(format!("{url}/api/displays/d/slideshow/image/..%2Fconfig"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
    }

    #[tokio::test]
    async fn rejects_bad_slideshows_before_connecting() {
        let (url, _dir) = start().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "d", "host": "192.0.2.10", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let png = || {
            let mut out = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(4, 4)
                .write_to(&mut out, image::ImageFormat::Png)
                .unwrap();
            reqwest::multipart::Part::bytes(out.into_inner()).file_name("a.png")
        };
        for (images, interval) in [(0, "30"), (2, "4"), (2, "24:01"), (2, "soon")] {
            let mut form = reqwest::multipart::Form::new().text("interval", interval);
            for _ in 0..images {
                form = form.part("image", png());
            }
            let r = c
                .post(format!("{url}/api/displays/d/slideshow"))
                .multipart(form)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{images} images every {interval}");
        }
    }

    #[tokio::test]
    async fn rejects_bad_schedules_before_connecting() {
        let (url, _dir) = start().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "d", "host": "192.0.2.10", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let png = || {
            let mut out = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(4, 4)
                .write_to(&mut out, image::ImageFormat::Png)
                .unwrap();
            reqwest::multipart::Part::bytes(out.into_inner()).file_name("a.png")
        };
        for (times, images, why) in [
            (vec![], 0, "no entries"),
            (vec!["8:00", "08:00"], 2, "same time twice"),
            (vec!["25:00"], 1, "bad time"),
            (vec!["8:00"], 0, "a time without an image"),
            (vec!["8:00"], 2, "an image without a time"),
        ] {
            let mut form = reqwest::multipart::Form::new();
            for t in times {
                form = form.text("at", t);
            }
            for _ in 0..images {
                form = form.part("image", png());
            }
            let r = c
                .post(format!("{url}/api/displays/d/schedule"))
                .multipart(form)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{why}");
        }
    }

    #[tokio::test]
    async fn rejects_bad_settings_before_connecting() {
        let (url, _dir) = start().await;
        let c = client();
        c.post(format!("{url}/api/displays"))
            .json(&json!({ "name": "d", "host": "192.0.2.10", "pin": "123456", "verify": false }))
            .send()
            .await
            .unwrap();
        let r = c
            .post(format!("{url}/api/displays/d/reset"))
            .json(&json!({ "kind": "everything" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            400,
            "unknown reset kind is refused before connecting"
        );
        let r = c
            .post(format!("{url}/api/displays/d/reset"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_client_error(), "the kind is required");
        for body in [
            json!({ "sleepTime": "4" }),
            json!({ "sleepTime": "24:00" }),
            json!({ "contentPlayer": "tv" }),
            json!({ "orientation": "landscape-upside-down" }),
            json!({ "backgroundColor": "pink" }),
            json!({ "backgroundColor": "9" }),
            json!({ "dailyRefresh": "25:00" }),
        ] {
            let r = c
                .put(format!("{url}/api/displays/d/settings"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{body}");
        }
        let r = c
            .put(format!("{url}/api/displays/nope/settings"))
            .json(&json!({ "orientation": "portrait" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
    }
}
