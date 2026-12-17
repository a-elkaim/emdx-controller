//! The thumbnail flow of the ePaper app (MDC `0xC7` / sub `0x54`).
//!
//! The phone never pulls a thumbnail. It sends the display a **callback URL**,
//! and the display later `POST`s a `multipart/form-data` upload to it:
//!
//! ```text
//! POST /device-thumbnail
//!   device_id, content_id, content_name, content_type, content_player_type,
//!   thumbnail_timestamp, schedule_downloaded_timestamp,
//!   and one file part whose *name* carries the image extension
//! ```
//!
//! [`Endpoint`] runs that receiver and hands the parsed [`Upload`] back to the
//! caller. The protocol was reverse-engineered from the ePaper app.

use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    extract::{multipart::MultipartRejection, ConnectInfo, DefaultBodyLimit, Multipart, State},
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
    serve::Listener,
    Router,
};
use chrono::Datelike as _;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::json;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::server::TlsStream;

/// The path the ePaper app registers (`ConfigWebServerRoutingKt`).
pub const CALLBACK_PATH: &str = "/device-thumbnail";
/// The app's embedded server ports: `NON_SECURITY_PORT` / `SECURITY_PORT`.
pub const NON_SECURE_PORT: u16 = 6868;
/// Used when the app runs with "Secure Mobile CMS" (needs the cert command `0xD2/0x20`).
pub const SECURE_PORT: u16 = 6869;

/// Every saved thumbnail is named `thumbnail_<uuid>.<ext>`, like the app's own files.
const SAVED_PREFIX: &str = "thumbnail_";

/// Refuse absurd uploads; a panel's JPEG is well under this.
pub const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

/// The URL to put in the MDC `0xC7/0x54` payload (`NettyEmbeddedServer.Companion.c()`).
pub fn callback_url(local_ip: &str, port: u16, secure: bool) -> String {
    let scheme = if secure { "https" } else { "http" };
    format!("{scheme}://{local_ip}:{port}{CALLBACK_PATH}")
}

/// How long a display gets to finish the TLS handshake with the HTTPS receiver.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// The self-signed certificate of the HTTPS receiver, like the app's
/// `SelfSignedCertificateGenerator` (`CN=ePaper CMS Server`, SANs `0.0.0.0`,
/// `localhost`; we add our LAN address too). The display is handed its PEM with
/// MDC `0xD2/0x20` ([`crate::mdc::Session::push_cms_cert`]) before it uploads.
///
/// The app's key is RSA-4096; `ring` can only generate ECDSA keys, so this one is P-256.
#[derive(Clone)]
pub struct CmsCert {
    /// `-----BEGIN CERTIFICATE-----\n…\n-----END CERTIFICATE-----`, 64-char lines,
    /// `\n` line ends and no trailing newline, exactly like the app's `d()`.
    pub pem: String,
    config: Arc<rustls::ServerConfig>,
}

impl CmsCert {
    /// The one certificate of this process, made on first use. Like the app, whose
    /// single server answers for content and thumbnails alike: the display keeps one
    /// `CMSServer.crt`, so every server here must present the same one.
    ///
    /// With a file set by [`CmsCert::keep_in`], it is also the one of every other emdx
    /// process: a thumbnail the display posts after `emdx show-image` reaches
    /// `emdx serve`, or `emdx thumbnail --listen-only`, only if they present the
    /// certificate it was last given.
    pub fn shared(local_ip: &str) -> Result<Self> {
        static SHARED: std::sync::Mutex<Option<CmsCert>> = std::sync::Mutex::new(None);
        let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cert) = shared.as_ref() {
            return Ok(cert.clone());
        }
        let cert = match STORE.get() {
            Some(path) => Self::load_or_create(path, local_ip)?,
            None => Self::generate(local_ip)?.0,
        };
        *shared = Some(cert.clone());
        Ok(cert)
    }

    /// Keep the certificate and its key in `path` (owner-only), made there on first
    /// use and reused by every emdx process after that. Set once, before any server
    /// starts; later calls are ignored.
    pub fn keep_in(path: PathBuf) {
        let _ = STORE.set(path);
    }

    fn load_or_create(path: &Path, local_ip: &str) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => match Self::from_saved(&text) {
                Ok(cert) => return Ok(cert),
                Err(e) => crate::say_err!(
                    "⚠️  Making a new certificate, {} is unusable: {e:#}",
                    path.display()
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
        let (cert, key_pem) = Self::generate(local_ip)?;
        let saved = format!("{}\n{key_pem}", cert.pem);
        if let Err(e) = write_private(path, saved.as_bytes()) {
            // Still usable by this process; only other processes can't share it
            crate::say_err!("⚠️  Couldn't save the certificate to {}: {e:#}", path.display());
        }
        Ok(cert)
    }

    /// The certificate PEM followed by its PKCS#8 key PEM, as [`load_or_create`] saves them.
    fn from_saved(text: &str) -> Result<Self> {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        const END: &str = "-----END CERTIFICATE-----";
        let end = text.find(END).context("no certificate in it")? + END.len();
        let pem = text[..end].trim().to_string();
        let der = CertificateDer::from_pem_slice(pem.as_bytes()).context("bad certificate")?;
        let key = PrivateKeyDer::from_pem_slice(&text.as_bytes()[end..]).context("bad key")?;
        Ok(Self {
            pem,
            config: server_config(der, key)?,
        })
    }

    pub fn generate(local_ip: &str) -> Result<(Self, String)> {
        let mut names = vec!["0.0.0.0".to_string(), "localhost".to_string()];
        if !local_ip.is_empty() && !names.iter().any(|n| n == local_ip) {
            names.push(local_ip.to_string());
        }
        let mut params = rcgen::CertificateParams::new(names)?;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "ePaper CMS Server");
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        let pem = cert.pem().replace("\r\n", "\n").trim_end().to_string();
        let key_pem = key.serialize_pem();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        Ok((
            Self {
                pem,
                config: server_config(cert.der().clone(), key)?,
            },
            key_pem,
        ))
    }
}

/// Where [`CmsCert::shared`] keeps the certificate, if anywhere.
static STORE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn server_config(
    cert: rustls::pki_types::CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<rustls::ServerConfig>> {
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)?;
    Ok(Arc::new(config))
}

/// Write `bytes` to `path` atomically, readable by the owner only (it holds a private key).
/// On Windows the file inherits its folder's access list: in the user's profile
/// (`%APPDATA%`), only that user (and administrators) can read it.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// TCP + TLS, so the receiver can serve `https://…:6869` like the app's Netty server.
/// A failed handshake is reported (a display refusing our certificate shows up here).
///
/// Each handshake runs in a task of its own: done in `accept`, one client that
/// connects and sends nothing would hold up every other connection until it timed out.
pub(crate) struct TlsListener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
    accepting: tokio::task::JoinHandle<()>,
}

impl TlsListener {
    pub(crate) fn new(tcp: TcpListener, cert: &CmsCert, what: &'static str) -> Self {
        let config = cert.config.clone();
        let local = tcp
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let (tx, ready) = mpsc::channel(16);
        let mut tcp = tcp;
        let accepting = tokio::spawn(async move {
            loop {
                let (stream, addr) = Listener::accept(&mut tcp).await;
                crate::say!("🔌 {addr} connected to the {what} (TLS)");
                let (config, tx) = (config.clone(), tx.clone());
                tokio::spawn(async move {
                    match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, handshake(stream, config))
                        .await
                    {
                        Ok(Ok(tls)) => {
                            let _ = tx.send((tls, addr)).await;
                        }
                        Ok(Err(e)) => crate::say_err!("⚠️  TLS handshake with {addr} failed: {e}"),
                        Err(_) => crate::say_err!("⚠️  TLS handshake with {addr} timed out"),
                    }
                });
            }
        });
        Self {
            ready,
            local,
            accepting,
        }
    }
}

/// A TLS handshake in two steps, so a failure says when the client gave up: before
/// its first message (it dropped the connection: nothing to do with the
/// certificate), or after seeing the certificate (a display that trusts another one,
/// pushed by another program since, refuses it so)
async fn handshake(
    stream: TcpStream,
    config: Arc<rustls::ServerConfig>,
) -> std::result::Result<TlsStream<TcpStream>, String> {
    let start = tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream)
        .await
        .map_err(|e| format!("{e}, before any TLS message from it (it dropped the connection)"))?;
    {
        let hello = start.client_hello();
        tracing::debug!(
            "TLS hello: server name {:?}, {} cipher suites",
            hello.server_name(),
            hello.cipher_suites().len()
        );
    }
    start.into_stream(config).await.map_err(|e| {
        format!(
            "{e}, after it received this computer's certificate. It may trust another one: \
             one pushed since by another program (the Samsung app, another emdx), or \
             before this certificate was made"
        )
    })
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(conn) => conn,
            // The accepting task is gone: nothing more will come
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}

/// One `POST /device-thumbnail` upload.
#[derive(Debug, Clone, Default)]
pub struct Upload {
    /// The display's serial number.
    pub device_id: String,
    pub content_id: Option<String>,
    pub content_name: Option<String>,
    pub content_type: Option<String>,
    pub content_player_type: Option<String>,
    pub thumbnail_timestamp: Option<String>,
    /// Sent as `HH:mm MM/dd` by the display.
    pub schedule_downloaded_timestamp: Option<String>,
    /// Multipart name of the image part (`thumbnail.jpg` in the app's own logs).
    pub part_name: String,
    /// `filename="…"` of that part, when the display sets one.
    pub file_name: Option<String>,
    /// `Content-Type` of that part, when the display sets one.
    pub part_content_type: Option<String>,
    pub bytes: Vec<u8>,
    /// Set by [`Upload::save`]: where this upload was written.
    pub saved: Option<PathBuf>,
    /// Who sent it (the receiver fills it in)
    pub peer: Option<IpAddr>,
    /// Parts we don't know about yet — handy while reverse engineering a real panel.
    pub extra: BTreeMap<String, String>,
}

impl Upload {
    /// Extension of the image, taken from `filename=` first, then from the part name
    /// (the app takes it from the part name, last `.` wins).
    pub fn extension(&self) -> String {
        for candidate in [self.file_name.as_deref(), Some(self.part_name.as_str())] {
            let Some(c) = candidate else { continue };
            if let Some((_, ext)) = c.rsplit_once('.') {
                let ext = ext.trim().to_ascii_lowercase();
                if !ext.is_empty()
                    && ext.len() <= 5
                    && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    return ext;
                }
            }
        }
        "jpg".to_string()
    }

    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// `HH:mm MM/dd`, the format the app parses with.
    pub fn schedule_time(&self) -> Option<chrono::NaiveDateTime> {
        self.schedule_downloaded_timestamp
            .as_deref()
            .and_then(parse_schedule_timestamp)
    }

    /// `<out_dir>/<device_id>/thumbnail_<uuid>.<ext>` — the app's layout
    /// (`ServerDatabaseHelper.o(deviceId)` + `thumbnail_<uuid>.<ext>`).
    pub fn path_in(&self, out_dir: &Path) -> PathBuf {
        let dir = self.device_dir(out_dir);
        dir.join(format!(
            "{SAVED_PREFIX}{}.{}",
            uuid::Uuid::new_v4(),
            self.extension()
        ))
    }

    pub fn device_dir(&self, out_dir: &Path) -> PathBuf {
        out_dir.join(sanitize_component(&self.device_id))
    }

    /// Save the image and remember the path. The app does the same, then rotates the
    /// file in place for portrait panels (`CoreImage.imageRotation90`).
    ///
    /// Only the current thumbnail of a display is kept: once this one is written, the
    /// display's earlier ones (files named `thumbnail_…` in its folder) are deleted.
    pub async fn save(&mut self, out_dir: &Path) -> Result<PathBuf> {
        let path = self.path_in(out_dir);
        let dir = path.parent().context("the thumbnail path has no parent")?;
        // Owner-only, like the rest of emdx's files: what the displays show
        let mut builder = tokio::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder
            .create(dir)
            .await
            .with_context(|| format!("creating {}", dir.display()))?;
        tokio::fs::write(&path, &self.bytes)
            .await
            .with_context(|| format!("writing {}", path.display()))?;
        remove_older(dir, &path).await;
        self.saved = Some(path.clone());
        Ok(path)
    }

    /// Turn the saved image `degrees` clockwise (0, 90, 180 or 270), as the app does
    /// for portrait panels. It is rewritten as a JPEG, so a file saved under another
    /// extension moves to `.jpg`; [`Upload::saved`] follows it.
    pub async fn rotate_saved(&mut self, degrees: u16) -> Result<PathBuf> {
        let path = self.saved.clone().context("the upload was not saved")?;
        if degrees.is_multiple_of(360) {
            return Ok(path);
        }
        let bytes = self.bytes.clone();
        let rotated = tokio::task::spawn_blocking(move || {
            crate::imaging::rotate_jpeg(&bytes, degrees % 360, crate::imaging::QUALITY_DEFAULT)
        })
        .await??;
        let new_path = path.with_extension("jpg");
        tokio::fs::write(&new_path, &rotated)
            .await
            .with_context(|| format!("writing {}", new_path.display()))?;
        if new_path != path {
            let _ = tokio::fs::remove_file(&path).await;
        }
        self.bytes = rotated;
        self.saved = Some(new_path.clone());
        Ok(new_path)
    }

    /// `device-dir/file` of the saved file, ready to put in a URL
    pub fn relative_path(&self) -> Option<String> {
        self.saved.as_deref().and_then(saved_relative)
    }

    /// The metadata as JSON (for the web API and for saving next to the image).
    pub fn metadata_json(&self) -> serde_json::Value {
        json!({
            "deviceId": self.device_id,
            "contentId": self.content_id,
            "contentName": self.content_name,
            "contentType": self.content_type,
            "contentPlayerType": self.content_player_type,
            "thumbnailTimestamp": self.thumbnail_timestamp.as_deref().map(local_time_text),
            "scheduleDownloadedTimestamp":
                self.schedule_downloaded_timestamp.as_deref().map(local_time_text),
            "partName": self.part_name,
            "fileName": self.file_name,
            "partContentType": self.part_content_type,
            "bytes": self.bytes.len(),
            "extraParts": self.extra,
        })
    }

    /// Human-readable summary lines (for the CLI).
    pub fn summary(&self) -> Vec<String> {
        let mut lines = Vec::new();
        macro_rules! push {
            ($label:literal, $value:expr) => {
                if let Some(v) = $value {
                    lines.push(format!("{:<24}{}", $label, v));
                }
            };
        }
        push!("Device", Some(self.device_id.as_str()));
        push!("Content", self.content_name.clone());
        push!("Content id", self.content_id.clone());
        push!("Content type", self.content_type.clone());
        push!("Player type", self.content_player_type.clone());
        push!(
            "Thumbnail stamp",
            self.thumbnail_timestamp.as_deref().map(local_time_text)
        );
        push!(
            "Content downloaded",
            self.schedule_time()
                .map(|t| t.format("%H:%M %m/%d").to_string())
                .or_else(|| self.schedule_downloaded_timestamp.as_deref().map(local_time_text))
        );
        push!("Multipart part", Some(self.part_name.as_str()));
        push!("Filename", self.file_name.clone());
        push!("Part content type", self.part_content_type.clone());
        lines.push(format!("{:<24}{} bytes", "Image", self.bytes.len()));
        for (name, value) in &self.extra {
            lines.push(format!(
                "{:<24}{value}  (unknown part)",
                format!("Part {name}")
            ));
        }
        lines
    }
}

/// The `device-dir/file` form of a saved thumbnail, safe to put in a URL
/// Delete the thumbnails in `dir` other than `keep`: only files emdx itself named
/// (`thumbnail_…`), so nothing else in a chosen `--out` folder is touched.
async fn remove_older(dir: &Path, keep: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(SAVED_PREFIX));
        let file = entry.file_type().await.is_ok_and(|t| t.is_file());
        if ours && file && path != keep {
            if let Err(e) = tokio::fs::remove_file(&path).await {
                crate::say_err!(
                    "⚠️  Couldn't delete the old thumbnail {}: {e}",
                    path.display()
                );
            }
        }
    }
}

pub fn saved_relative(path: &Path) -> Option<String> {
    let mut parts = path.components().rev();
    let file = parts.next()?.as_os_str().to_string_lossy().to_string();
    let dir = parts.next()?.as_os_str().to_string_lossy().to_string();
    (is_saved_name(&file) && safe_component(&dir)).then(|| format!("{dir}/{file}"))
}

/// Resolve a `device-dir/file` pair inside `root`, refusing anything else
pub fn resolve_saved(root: &Path, relative: &str) -> Option<PathBuf> {
    let (dir, file) = relative.split_once('/')?;
    if relative.contains('\\') || relative.contains('\0') {
        return None;
    }
    if !safe_component(dir) || !is_saved_name(file) {
        return None;
    }
    let path = root.join(dir).join(file);
    path.is_file().then_some(path)
}

/// Only our own `thumbnail_…` files may be served back
fn is_saved_name(file: &str) -> bool {
    file.starts_with(SAVED_PREFIX) && safe_component(file)
}

fn safe_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// A display timestamp as `2026-12-15 14:21:54` is in UTC (an EM32DX said 14:21 at
/// 15:21 in Paris): this computer's local time, with its offset. Any other text
/// is kept as the display sent it.
pub fn local_time_text(text: &str) -> String {
    chrono::NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S")
        .map(|utc| {
            utc.and_utc()
                .with_timezone(&chrono::Local)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        })
        .unwrap_or_else(|_| text.to_string())
}

/// `HH:mm MM/dd` (`14:23 06/29`), the app's format; the year is this year.
pub fn parse_schedule_timestamp(text: &str) -> Option<chrono::NaiveDateTime> {
    let year = chrono::Local::now().date_naive().year();
    chrono::NaiveDateTime::parse_from_str(&format!("{year} {text}"), "%Y %H:%M %m/%d").ok()
}

/// Non-alphanumerics become `_`, so a serial can never escape the output directory.
fn sanitize_component(s: &str) -> String {
    let clean: String = s
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let clean = clean.trim_matches('_').to_string();
    if clean.is_empty() {
        "unknown-device".to_string()
    } else {
        clean
    }
}

// ─── Receiver ────────────────────────────────────────────────────────────────

/// Which senders the receiver takes uploads from; see [`Endpoint::accept_from`]
pub type PeerFilter = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// The sender's address, for any listener whose address is a socket address (axum
/// only provides it for a plain `TcpListener`)
#[derive(Clone, Copy, Debug)]
pub(crate) struct Peer(pub(crate) SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TlsListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, TlsListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, PlainListener>>
    for Peer
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, PlainListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TcpListener>> for Peer {
    fn connect_info(stream: axum::serve::IncomingStream<'_, TcpListener>) -> Self {
        Peer(*stream.remote_addr())
    }
}

/// Plain TCP that says when something connects: tells "nothing reached us"
/// (firewall, display never tried) apart from "it connected but was refused"
struct PlainListener(TcpListener);

impl Listener for PlainListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (tcp, addr) = Listener::accept(&mut self.0).await;
        crate::say!("🔌 {addr} connected to the thumbnail receiver");
        (tcp, addr)
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

#[derive(Clone)]
struct Receiver {
    out_dir: PathBuf,
    tx: mpsc::UnboundedSender<Upload>,
    /// `None`: anyone (until [`Endpoint::accept_from`] is called)
    filter: Arc<RwLock<Option<PeerFilter>>>,
}

/// A running `POST /device-thumbnail` receiver.
pub struct Endpoint {
    pub local_ip: String,
    pub port: u16,
    /// What to put in the MDC `0xC7/0x54` payload.
    pub url: String,
    /// PEM to push with MDC `0xD2/0x20` when the receiver speaks HTTPS.
    pub cert_pem: Option<String>,
    rx: mpsc::UnboundedReceiver<Upload>,
    server: tokio::task::JoinHandle<()>,
    filter: Arc<RwLock<Option<PeerFilter>>>,
}

impl Endpoint {
    /// Bind `port` (falling back to an ephemeral one when it is taken) and serve
    /// [`CALLBACK_PATH`] over plain HTTP.
    pub async fn start(
        local_ip: &str,
        preferred_port: u16,
        out_dir: impl Into<PathBuf>,
    ) -> Result<Self> {
        Self::launch(local_ip, preferred_port, out_dir.into(), None).await
    }

    /// Like [`Endpoint::start`], over HTTPS with this process's [`CmsCert`]: what the app
    /// does by default ("Secure Mobile CMS", port [`SECURE_PORT`]).
    pub async fn start_secure(
        local_ip: &str,
        preferred_port: u16,
        out_dir: impl Into<PathBuf>,
    ) -> Result<Self> {
        let cert = CmsCert::shared(local_ip)?;
        Self::launch(local_ip, preferred_port, out_dir.into(), Some(cert)).await
    }

    async fn launch(
        local_ip: &str,
        preferred_port: u16,
        out_dir: PathBuf,
        cert: Option<CmsCert>,
    ) -> Result<Self> {
        let listener =
            crate::cms::bind_preferred_or_spare(preferred_port, "receiving thumbnails").await?;
        let port = listener.local_addr()?.port();
        let (tx, rx) = mpsc::unbounded_channel();
        let filter: Arc<RwLock<Option<PeerFilter>>> = Arc::default();
        let receiver = Receiver {
            out_dir,
            tx,
            filter: filter.clone(),
        };
        let app = Router::new()
            .route(CALLBACK_PATH, post(handle))
            .fallback(unexpected)
            .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
            .with_state(receiver);
        let secure = cert.is_some();
        let cert_pem = cert.as_ref().map(|c| c.pem.clone());
        let server = match cert {
            Some(cert) => {
                let listener = TlsListener::new(listener, &cert, "thumbnail receiver");
                tokio::spawn(async move {
                    let _ =
                        axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
                            .await;
                })
            }
            None => {
                let listener = PlainListener(listener);
                tokio::spawn(async move {
                    let _ =
                        axum::serve(listener, app.into_make_service_with_connect_info::<Peer>())
                            .await;
                })
            }
        };
        Ok(Self {
            local_ip: local_ip.to_string(),
            port,
            url: callback_url(local_ip, port, secure),
            cert_pem,
            rx,
            server,
            filter,
        })
    }

    /// Only take uploads from senders `allow` accepts (the displays emdx talks to);
    /// anything else is refused before its body is read. Without it, anyone that can
    /// reach the port can make this machine store files.
    pub fn accept_from(&self, allow: PeerFilter) {
        *self.filter.write().unwrap_or_else(|e| e.into_inner()) = Some(allow);
    }

    /// The callback URL for a display: this machine's address as that display
    /// reaches it (`local_ip` may not be on the display's network).
    pub fn url_for(&self, display_host: &str) -> String {
        let ip = crate::local_ip::get_local_ip(Some(display_host));
        let ip = if ip.is_empty() {
            self.local_ip.clone()
        } else {
            ip
        };
        callback_url(&ip, self.port, self.cert_pem.is_some())
    }

    /// Wait up to `timeout` for the display's upload.
    pub async fn wait(&mut self, timeout: Duration) -> Result<Upload> {
        tokio::time::timeout(timeout, self.rx.recv())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "the display did not upload a thumbnail to {} within {} seconds",
                    self.url,
                    timeout.as_secs()
                )
            })?
            .context("the upload receiver stopped")
    }

    /// The next upload, or `None` once the receiver is gone.
    pub async fn next(&mut self) -> Option<Upload> {
        self.rx.recv().await
    }

    /// Stop the HTTP server.
    pub fn shutdown(self) {
        self.server.abort();
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn handle(
    State(receiver): State<Receiver>,
    ConnectInfo(Peer(peer)): ConnectInfo<Peer>,
    mp: Result<Multipart, MultipartRejection>,
) -> Response {
    let ip = peer.ip().to_canonical();
    let allowed = match receiver
        .filter
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        Some(allow) => allow(ip),
        None => true,
    };
    if !allowed {
        crate::say_err!("⚠️  Refused an upload from {ip}: not a display emdx knows");
        return (StatusCode::FORBIDDEN, "Not a known display").into_response();
    }
    let mp = match mp {
        Ok(mp) => mp,
        Err(e) => {
            crate::say_err!("⚠️  POST {CALLBACK_PATH} is not a multipart upload: {e}");
            return e.into_response();
        }
    };
    match receiver.receive(mp, ip).await {
        Ok(_) => StatusCode::OK.into_response(),
        Err((status, message)) => {
            crate::say_err!("⚠️  Refused an upload ({status}): {message}");
            (status, message).into_response()
        }
    }
}

/// Anything but `POST /device-thumbnail`: report it, a real panel may differ from the app
async fn unexpected(method: Method, uri: Uri) -> StatusCode {
    crate::say_err!("⚠️  Unexpected request on the thumbnail receiver: {method} {uri}");
    StatusCode::NOT_FOUND
}

impl Receiver {
    /// Parse the upload, save it like the app does, and report it to the listener.
    async fn receive(&self, mp: Multipart, peer: IpAddr) -> Result<PathBuf, (StatusCode, String)> {
        let mut upload = parse_parts(mp).await?;
        upload.peer = Some(peer);
        let path = upload.save(&self.out_dir).await.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Server error: {e:#}"),
            )
        })?;
        let _ = self.tx.send(upload);
        Ok(path)
    }
}

/// The file part of the upload, before it is folded into an [`Upload`].
#[derive(Default)]
struct ImagePart {
    name: String,
    file_name: Option<String>,
    content_type: Option<String>,
    bytes: Vec<u8>,
}

/// Read every part, mirroring the app's handler (which logs `device-thumbnail part - name: value`).
async fn parse_parts(mut mp: Multipart) -> Result<Upload, (StatusCode, String)> {
    let bad = |msg: String| (StatusCode::BAD_REQUEST, msg);
    let mut upload = Upload::default();
    let mut image: Option<ImagePart> = None;

    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                // axum reports a missing boundary, a malformed part, or a size breach
                return Err(if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "upload too large".to_string(),
                    )
                } else {
                    bad(format!("malformed multipart upload: {e}"))
                });
            }
        };
        let name = field.name().unwrap_or("").to_string();
        let file_name = field.file_name().map(str::to_string);
        let part_type = field.content_type().map(str::to_string);
        // A part with a filename is a file part; the app keys the extension off the name.
        let is_file = file_name.is_some() || name.contains('.');

        let mut field = field;
        let bytes = read_bounded(&mut field).await?;
        if is_file {
            match &mut image {
                Some(part) => {
                    // Keep the largest file part if a panel sends several
                    if bytes.len() > part.bytes.len() {
                        part.bytes = bytes;
                    }
                }
                None => {
                    image = Some(ImagePart {
                        name,
                        file_name,
                        content_type: part_type,
                        bytes,
                    })
                }
            }
            continue;
        }
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        match name.as_str() {
            "device_id" => upload.device_id = text,
            "content_id" => upload.content_id = Some(text),
            "content_name" if text != "null" && !text.is_empty() => {
                upload.content_name = Some(text)
            }
            "content_type" => upload.content_type = Some(text),
            "content_player_type" => upload.content_player_type = Some(text),
            "thumbnail_timestamp" => upload.thumbnail_timestamp = Some(text),
            "schedule_downloaded_timestamp" => upload.schedule_downloaded_timestamp = Some(text),
            _ => {
                upload.extra.insert(name, text);
            }
        }
    }

    let Some(part) = image else {
        return Err(bad("the upload carries no image part".to_string()));
    };
    if part.bytes.is_empty() {
        return Err(bad("the image part is empty".to_string()));
    }
    if upload.device_id.is_empty() {
        return Err(bad("Invalid device id: ".to_string()));
    }
    upload.part_name = part.name;
    upload.file_name = part.file_name;
    upload.part_content_type = part.content_type;
    upload.bytes = part.bytes;
    Ok(upload)
}

async fn read_bounded(
    field: &mut axum::extract::multipart::Field<'_>,
) -> Result<Vec<u8>, (StatusCode, String)> {
    let mut out = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("malformed multipart upload: {e}"),
        )
    })? {
        if out.len() + chunk.len() > MAX_UPLOAD_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload too large".to_string(),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// The default thumbnails folder, readable by its owner only (also when it was made
/// earlier, readable by the group). On Windows it inherits the access list of the
/// folder it is made in (in the user's profile: that user only).
pub fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restricting {}", dir.display()))?;
    }
    Ok(())
}

/// `emdx thumbnail` and `emdx serve` write here unless `--out` says otherwise:
/// `<config dir>/thumbnails`.
pub fn default_out_dir(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(p) => p.join("thumbnails"),
        None => PathBuf::from("thumbnails"),
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn only_the_current_thumbnail_of_a_display_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let upload = |serial: &str| Upload {
            device_id: serial.into(),
            part_name: "thumbnail.jpg".into(),
            bytes: vec![1, 2, 3],
            ..Default::default()
        };
        let first = upload("SN1").save(dir.path()).await.unwrap();
        let other = upload("SN2").save(dir.path()).await.unwrap();
        // Something of the user's own in that folder: never touched
        let theirs = first.parent().unwrap().join("notes.txt");
        std::fs::write(&theirs, b"mine").unwrap();
        let second = upload("SN1").save(dir.path()).await.unwrap();

        assert!(second.exists());
        assert!(!first.exists(), "the display's previous thumbnail is gone");
        assert!(other.exists(), "another display's is kept");
        assert!(theirs.exists());
        let left: Vec<_> = std::fs::read_dir(second.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
    }

    #[tokio::test]
    async fn rotate_saved_turns_the_file_upright() {
        let dir = tempfile::tempdir().unwrap();
        let img = image::RgbImage::new(64, 36);
        let mut upload = Upload {
            device_id: "SN1".into(),
            part_name: "thumbnail.jpg".into(),
            bytes: crate::imaging::encode_jpeg_rgb(&img, 90).unwrap(),
            ..Default::default()
        };
        let saved = upload.save(dir.path()).await.unwrap();
        assert_eq!(upload.rotate_saved(0).await.unwrap(), saved);
        let rotated = upload.rotate_saved(90).await.unwrap();
        assert_eq!(rotated, saved);
        let on_disk = std::fs::read(&rotated).unwrap();
        assert_eq!(crate::imaging::dimensions(&on_disk).unwrap(), (36, 64));
        assert_eq!(on_disk, upload.bytes);
    }

    use super::*;

    #[test]
    fn callback_url_matches_the_app_route() {
        assert_eq!(
            callback_url("192.168.1.5", 6868, false),
            "http://192.168.1.5:6868/device-thumbnail"
        );
        assert_eq!(
            callback_url("192.168.1.5", 6869, true),
            "https://192.168.1.5:6869/device-thumbnail"
        );
        assert_eq!(CALLBACK_PATH, "/device-thumbnail");
        assert_eq!((NON_SECURE_PORT, SECURE_PORT), (6868, 6869));
    }

    #[test]
    fn extension_comes_from_the_part_name() {
        let mut u = Upload {
            part_name: "thumbnail.jpg".into(),
            ..Default::default()
        };
        assert_eq!(u.extension(), "jpg");
        u = Upload {
            part_name: "image".into(),
            file_name: Some("photo.PNG".into()),
            ..Default::default()
        };
        assert_eq!(u.extension(), "png");
        u = Upload {
            part_name: "no-ext".into(),
            ..Default::default()
        };
        assert_eq!(u.extension(), "jpg");
        u = Upload {
            part_name: "bad/../..".into(),
            ..Default::default()
        };
        assert_eq!(u.extension(), "jpg");
    }

    #[test]
    fn device_dir_stays_inside_the_output_dir() {
        let u = Upload {
            device_id: "SN 12/34".into(),
            ..Default::default()
        };
        assert_eq!(u.device_dir(Path::new("/t")), PathBuf::from("/t/SN_12_34"));
        let u = Upload {
            device_id: "../../etc".into(),
            ..Default::default()
        };
        assert_eq!(u.device_dir(Path::new("/t")), PathBuf::from("/t/etc"));
        let u = Upload {
            device_id: String::new(),
            ..Default::default()
        };
        assert_eq!(
            u.device_dir(Path::new("/t")),
            PathBuf::from("/t/unknown-device")
        );
    }

    #[test]
    fn thumbnail_filename_pattern() {
        let u = Upload {
            device_id: "SN1".into(),
            part_name: "thumb.webp".into(),
            ..Default::default()
        };
        let p = u.path_in(Path::new("/cache"));
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("thumbnail_"));
        assert!(name.ends_with(".webp"));
        assert_eq!(p.parent(), Some(Path::new("/cache/SN1")));
    }

    #[test]
    fn display_timestamps_are_utc_shown_in_local_time() {
        let local = local_time_text("2026-12-15 14:21:54");
        let parsed = chrono::DateTime::parse_from_rfc3339(&local).unwrap();
        assert_eq!(
            parsed.with_timezone(&chrono::Utc).to_rfc3339(),
            "2026-12-15T14:21:54+00:00"
        );
        // Not that format: as sent
        assert_eq!(local_time_text("14:23 06/29"), "14:23 06/29");
        assert_eq!(local_time_text("1751209800"), "1751209800");
    }

    #[test]
    fn schedule_timestamp_uses_the_app_format() {
        let t = parse_schedule_timestamp("14:23 06/29").expect("parses");
        assert_eq!(t.format("%H:%M %m/%d").to_string(), "14:23 06/29");
        assert!(parse_schedule_timestamp("not a time").is_none());
    }

    #[test]
    fn a_saved_thumbnail_can_be_served_back_by_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("SN123")).unwrap();
        std::fs::write(root.join("SN123/thumbnail_x.jpg"), b"x").unwrap();
        std::fs::write(root.join("SN123/other.png"), b"x").unwrap();
        let rel = saved_relative(&root.join("SN123/thumbnail_x.jpg")).unwrap();
        assert_eq!(rel, "SN123/thumbnail_x.jpg");
        assert_eq!(saved_relative(Path::new("/tmp/a.jpg")), None);
        // Nothing that walks out of the folder is accepted
        assert_eq!(
            resolve_saved(root, "SN123/thumbnail_x.jpg").unwrap(),
            root.join("SN123/thumbnail_x.jpg")
        );
        assert_eq!(resolve_saved(root, "SN123/missing.jpg"), None, "must exist");
        for bad in [
            "../SN123/x.jpg",
            "SN123/../../etc/passwd",
            "SN123",
            "SN123/a/b.jpg",
            "SN123/..",
            "SN123/x.jpg\0",
            "SN123/other.png",
        ] {
            assert_eq!(resolve_saved(root, bad), None, "{bad}");
        }
    }

    #[test]
    fn summary_reports_the_known_fields() {
        let u = Upload {
            device_id: "SN1".into(),
            content_name: Some("Poster".into()),
            content_type: Some("ImageContent".into()),
            schedule_downloaded_timestamp: Some("09:05 01/02".into()),
            extra: [("weird_part".to_string(), "42".to_string())].into(),
            ..Default::default()
        };
        let s = u.summary().join("\n");
        assert!(s.contains("Poster"));
        assert!(s.contains("ImageContent"));
        assert!(s.contains("09:05 01/02"));
        assert!(s.contains("weird_part"));
        assert!(u.metadata_json()["extraParts"]["weird_part"] == "42");
    }

    #[test]
    fn cms_cert_pem_has_the_apps_shape() {
        let cert = CmsCert::generate("192.168.1.5").unwrap().0;
        assert!(cert.pem.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(cert.pem.ends_with("\n-----END CERTIFICATE-----"));
        assert!(!cert.pem.contains('\r'));
        assert!(cert.pem.lines().all(|l| l.len() <= 64));
    }

    /// Every emdx process must present the certificate the display was last given
    #[test]
    fn a_saved_cms_cert_is_reused_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cms-server.pem");
        let first = CmsCert::load_or_create(&path, "192.168.1.5").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let again = CmsCert::load_or_create(&path, "10.0.0.2").unwrap();
        assert_eq!(first.pem, again.pem);

        // A damaged file is replaced, not fatal
        std::fs::write(&path, "junk").unwrap();
        let fresh = CmsCert::load_or_create(&path, "192.168.1.5").unwrap();
        assert_ne!(fresh.pem, first.pem);
        assert_eq!(CmsCert::load_or_create(&path, "").unwrap().pem, fresh.pem);
    }

    #[cfg(unix)]
    #[test]
    fn the_thumbnails_folder_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("thumbnails");
        // Made earlier, readable by the group: tightened
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o775)).unwrap();
        create_private_dir(&folder).unwrap();
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn default_out_dir_sits_next_to_the_config() {
        assert_eq!(
            default_out_dir(Path::new("/home/me/.config/emdx/config.json")),
            PathBuf::from("/home/me/.config/emdx/thumbnails")
        );
    }

    /// Feed the real parser a body exactly like a panel's upload.
    async fn parse(body: String, boundary: &str) -> Result<Upload, (StatusCode, String)> {
        use axum::{extract::FromRequest, http::Request};
        let req = Request::builder()
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from(body))
            .unwrap();
        let mp = <Multipart as FromRequest<()>>::from_request(req, &())
            .await
            .map_err(|e| {
                let res = e.into_response();
                (res.status(), "invalid request".to_string())
            })?;
        parse_parts(mp).await
    }

    fn multipart(boundary: &str, parts: &[(&str, &str, Option<&str>)]) -> String {
        let mut body = String::new();
        for (name, value, filename) in parts {
            body.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\""
            ));
            if let Some(f) = filename {
                body.push_str(&format!("; filename=\"{f}\""));
            }
            body.push_str("\r\n\r\n");
            body.push_str(value);
            body.push_str("\r\n");
        }
        body.push_str(&format!("--{boundary}--\r\n"));
        body
    }

    #[tokio::test]
    async fn parses_a_panel_upload() {
        let body = multipart(
            "BOUNDARY",
            &[
                ("device_id", "SN12345", None),
                ("content_id", "ABC", None),
                ("content_name", "Poster", None),
                ("content_type", "ImageContent", None),
                ("content_player_type", "4", None),
                ("thumbnail_timestamp", "1751209800", None),
                ("schedule_downloaded_timestamp", "09:05 01/02", None),
                ("brand_new_part", "hello", None),
                ("thumbnail", "IMGDATA", Some("thumbnail.jpg")),
            ],
        );
        let u = parse(body, "BOUNDARY").await.expect("parses");
        assert_eq!(u.device_id, "SN12345");
        assert_eq!(u.content_id.as_deref(), Some("ABC"));
        assert_eq!(u.content_name.as_deref(), Some("Poster"));
        assert_eq!(u.content_player_type.as_deref(), Some("4"));
        assert_eq!(
            u.schedule_downloaded_timestamp.as_deref(),
            Some("09:05 01/02")
        );
        assert_eq!(u.extra["brand_new_part"], "hello");
        assert_eq!(u.part_name, "thumbnail");
        assert_eq!(u.file_name.as_deref(), Some("thumbnail.jpg"));
        assert_eq!(u.extension(), "jpg");
        assert_eq!(u.size(), 7);
    }

    #[tokio::test]
    async fn rejects_an_upload_without_an_image_or_serial() {
        let body = multipart("B", &[("device_id", "SN1", None)]);
        let (status, msg) = parse(body, "B").await.expect_err("no image part");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("no image part"), "{msg}");

        let body = multipart("B", &[("thumbnail", "data", Some("t.jpg"))]);
        let (status, msg) = parse(body, "B").await.expect_err("no device_id");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("Invalid device id"), "{msg}");
    }
}
