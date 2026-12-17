//! Sending content the way the Android ePaper app does: a small server shaped like
//! the app's embedded one (`NettyEmbeddedServer`), and the MDC commands that point
//! the display at it.
//!
//! - `GET /content?id=<content id>&content_type=<type>`: the manifest (JSON)
//! - `GET /image?path=<file name>`: one image
//! - `POST /content-transfer-progress`: the display reports how the download goes
//!
//! Like the app with its default "Secure Mobile CMS" setting, this is HTTPS on port
//! 6869 with a certificate the display is handed first (MDC `0xD2/0x20`); the app's
//! other mode is plain HTTP on port 6868 ([`set_plain_http`]). When the port is taken
//! (by `emdx serve`'s thumbnail receiver, for one) a spare one is used: the display
//! follows whatever URL it is given.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use tokio::{net::TcpListener, sync::mpsc};

use crate::{
    content::{self, ContentType, Slide},
    mdc::Device,
    thumbnail::{self, CmsCert, TlsListener},
};

static PLAIN_HTTP: AtomicBool = AtomicBool::new(false);

/// Ports content is served from when the app's own (6869, or 6868 over plain HTTP) is
/// taken, e.g. by `emdx serve`'s thumbnail receiver or another send in progress
pub const SPARE_PORTS: std::ops::RangeInclusive<u16> = 6870..=6879;

/// Listen on loopback only (instead of every interface) when set: for tests, so a
/// desktop firewall doesn't ask about each test program (Windows asks for every new
/// program that listens on the network). Displays can't reach such a server.
static LOOPBACK_ONLY: AtomicBool = AtomicBool::new(cfg!(test));

/// Make the content server and the thumbnail receiver listen on 127.0.0.1 only. For
/// tests, where the display is a mock on this computer.
#[doc(hidden)]
pub fn listen_on_loopback_only() {
    LOOPBACK_ONLY.store(true, Ordering::Relaxed);
}

/// Where servers the displays connect to listen: every interface (a display reaches
/// this computer over the LAN), or loopback in tests
pub(crate) fn listen_ip() -> std::net::IpAddr {
    if LOOPBACK_ONLY.load(Ordering::Relaxed) {
        std::net::Ipv4Addr::LOCALHOST.into()
    } else {
        std::net::Ipv4Addr::UNSPECIFIED.into()
    }
}

/// Listen on `preferred` (the app's port), else the first free one of
/// [`SPARE_PORTS`] (the thumbnail receiver of `emdx serve` holds 6869), so a
/// firewall rule can name them all; else any port, with a warning. `what` says
/// what for, in that warning.
pub(crate) async fn bind_preferred_or_spare(preferred: u16, what: &str) -> Result<TcpListener> {
    for port in std::iter::once(preferred).chain(SPARE_PORTS) {
        if let Ok(l) = TcpListener::bind(SocketAddr::new(listen_ip(), port)).await {
            return Ok(l);
        }
    }
    crate::say_err!(
        "⚠️  Ports {preferred} and {}-{} are all taken: {what} from a random port, which a \
         firewall may block",
        SPARE_PORTS.start(),
        SPARE_PORTS.end()
    );
    TcpListener::bind(SocketAddr::new(listen_ip(), 0))
        .await
        .with_context(|| format!("no free port for {what}"))
}

/// Serve content over plain HTTP on port 6868 instead of HTTPS on 6869 (the app
/// with "Secure Mobile CMS" turned off). Applies to everything sent afterwards.
pub fn set_plain_http(plain: bool) {
    PLAIN_HTTP.store(plain, Ordering::Relaxed);
}

/// An image to send: its bytes and file extension (`jpg`, `png`…)
#[derive(Debug, Clone)]
pub struct Image {
    pub bytes: Vec<u8>,
    pub ext: String,
}

impl Image {
    pub fn jpeg(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            ext: "jpg".into(),
        }
    }

    fn mime(&self) -> &'static str {
        match self.ext.to_ascii_lowercase().as_str() {
            "png" => "image/png",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "bmp" => "image/bmp",
            _ => "image/jpeg",
        }
    }
}

/// How long to wait for the display to fetch the images: a minute for the first
/// one, then 30 s for each further one
fn download_window(count: usize) -> Duration {
    Duration::from_secs(60 + 30 * count.saturating_sub(1) as u64)
}

/// What the server tells the sender
enum Event {
    /// Every image has been fetched
    AllFetched,
    /// A progress report: the overall status, and its error message
    Report(String, Option<String>),
}

struct Served {
    content_id: String,
    /// The display being sent to: progress reports from anyone else are ignored
    display: Option<std::net::IpAddr>,
    manifest: String,
    what: &'static str,
    /// File name, media type, bytes
    images: Vec<(String, &'static str, Vec<u8>)>,
    fetched: Mutex<Vec<bool>>,
    events: mpsc::UnboundedSender<Event>,
}

/// Show one image (the app's `ImageContent`). Returns `true` when the content
/// player had to be switched to mobile first.
pub async fn send_image(device: &Device, local_ip: &str, image: Image, name: &str) -> Result<bool> {
    deliver(
        device,
        local_ip,
        vec![image],
        ContentType::Image,
        "image",
        |_, slides| content::image_manifest(name, &slides[0], &content::create_time_now()),
    )
    .await
}

/// Serve `images` and the manifest `manifest` builds for them (it gets the content id
/// and one [`Slide`] per image, same order), hand the display the certificate and the
/// manifest URL, and wait until it has downloaded every image or reports the outcome.
/// `what` names the content in progress lines.
pub(crate) async fn deliver(
    device: &Device,
    local_ip: &str,
    images: Vec<Image>,
    content_type: ContentType,
    what: &'static str,
    manifest: impl FnOnce(&str, &[Slide]) -> String,
) -> Result<bool> {
    if images.is_empty() {
        bail!("nothing to send: no image");
    }
    let secure = !PLAIN_HTTP.load(Ordering::Relaxed);
    let preferred = if secure {
        thumbnail::SECURE_PORT
    } else {
        thumbnail::NON_SECURE_PORT
    };
    let listener = bind_preferred_or_spare(preferred, "serving the content").await?;
    let port = listener.local_addr()?.port();
    let base = format!(
        "{}://{local_ip}:{port}",
        if secure { "https" } else { "http" }
    );

    // A single image is its own content; in a playlist or a schedule every image
    // is a content of its own, with its own id and folder on the display
    let content_id = content::new_content_id();
    let slides: Vec<Slide> = images
        .iter()
        .enumerate()
        .map(|(n, image)| {
            let file_id = if content_type == ContentType::Image && n == 0 {
                content_id.clone()
            } else {
                content::new_content_id()
            };
            let file_name = format!("{file_id}.{}", image.ext);
            Slide {
                image_url: format!("{base}/image?path={file_name}"),
                file_name,
                file_id,
                file_size: image.bytes.len(),
            }
        })
        .collect();
    let manifest = manifest(&content_id, &slides);
    let url = format!(
        "{base}/content?id={content_id}&content_type={}",
        content_type.name()
    );

    let count = images.len();
    let (events, mut events_rx) = mpsc::unbounded_channel();
    let display = tokio::net::lookup_host((device.host.as_str(), 0))
        .await
        .ok()
        .and_then(|mut a| a.next())
        .map(|a| a.ip().to_canonical());
    let served = Arc::new(Served {
        content_id,
        display,
        manifest,
        what,
        images: images
            .into_iter()
            .zip(&slides)
            .map(|(image, slide)| (slide.file_name.clone(), image.mime(), image.bytes))
            .collect(),
        fetched: Mutex::new(vec![false; count]),
        events,
    });
    let app = Router::new()
        .route("/content", get(serve_manifest))
        .route("/image", get(serve_image))
        .route("/content-transfer-progress", post(progress))
        .with_state(served);
    let cert = if secure {
        Some(CmsCert::shared(local_ip)?)
    } else {
        None
    };
    let server = match &cert {
        Some(cert) => {
            let listener = TlsListener::new(listener, cert, "content server");
            tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<crate::thumbnail::Peer>(),
                )
                .await;
            })
        }
        None => tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<crate::thumbnail::Peer>(),
            )
            .await;
        }),
    };

    let result = async {
        let switched = device
            .push_cms_content(&url, cert.as_ref().map(|c| c.pem.as_str()))
            .await?;
        let wait = download_window(count);
        crate::say!(
            "⏳ Waiting for the display to download the {what} ({count} image{})...",
            if count == 1 { "" } else { "s" }
        );
        let _waiting = crate::log::wait_spinner(Some(wait));
        // Once it says it is downloading, only its verdict ends the wait (a big image
        // can take a while after we served it): not a moment of silence
        let mut downloading = false;
        let outcome = tokio::time::timeout(wait, async {
            let mut reported = false;
            loop {
                match events_rx.recv().await {
                    Some(Event::AllFetched) => {
                        // A display that reports its progress gets a moment to send
                        // the last one; otherwise just let the transfer finish
                        let grace = Duration::from_millis(if reported { 3000 } else { 500 });
                        loop {
                            let next = match downloading {
                                true => Some(events_rx.recv().await),
                                false => tokio::time::timeout(grace, events_rx.recv()).await.ok(),
                            };
                            match next {
                                Some(Some(Event::Report(status, message))) => {
                                    if let Some(failure) = failure(&status, message) {
                                        return Err(failure);
                                    }
                                    if status == "Successful" {
                                        return Ok(());
                                    }
                                    downloading = true;
                                }
                                Some(Some(Event::AllFetched)) => {}
                                Some(None) | None => return Ok(()),
                            }
                        }
                    }
                    Some(Event::Report(status, message)) => {
                        reported = true;
                        if let Some(failure) = failure(&status, message) {
                            return Err(failure);
                        }
                        if status == "Successful" {
                            return Ok(());
                        }
                        downloading = true;
                    }
                    None => return Ok(()),
                }
            }
        })
        .await
        .map_err(|_| match downloading {
            true => anyhow::anyhow!(
                "the display started downloading the {what} but didn't report it done within \
                 {} s: it may be too big, or in a format it can't show (JPEG and PNG work)",
                wait.as_secs()
            ),
            false => anyhow::anyhow!(
                "the display didn't download the {what} within {} s",
                wait.as_secs()
            ),
        })?;
        outcome.map_err(anyhow::Error::msg)?;
        Ok(switched)
    }
    .await;
    server.abort();
    result
}

/// The app's `ContentTransferStatus` values that end a transfer badly
fn failure(status: &str, message: Option<String>) -> Option<String> {
    matches!(status, "Failed" | "Cancelled").then(|| {
        format!(
            "the display reported the transfer as {}{}",
            status.to_lowercase(),
            message
                .filter(|m| !m.is_empty())
                .map(|m| format!(": {m}"))
                .unwrap_or_default()
        )
    })
}

/// `GET /content`: the manifest, with the app's `Cache-Control`
async fn serve_manifest(
    State(served): State<Arc<Served>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if query.get("id") != Some(&served.content_id) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Server error: content not found",
        )
            .into_response();
    }
    crate::say!("🔄 Serving the {} manifest...", served.what);
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "max-age=300"),
        ],
        served.manifest.clone(),
    )
        .into_response()
}

/// `GET /image?path=`: one image, as an attachment like the app sends it
async fn serve_image(
    State(served): State<Arc<Served>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let found = query
        .get("path")
        .and_then(|path| served.images.iter().position(|(name, ..)| name == path));
    let Some(n) = found else {
        return (StatusCode::BAD_REQUEST, "Image not found").into_response();
    };
    let (name, mime, bytes) = &served.images[n];
    let count = served.images.len();
    let done = {
        let mut fetched = served.fetched.lock().unwrap_or_else(|e| e.into_inner());
        fetched[n] = true;
        fetched.iter().filter(|x| **x).count()
    };
    crate::say!(
        "🔄 Serving image {}/{count} ({done}/{count} downloaded)",
        n + 1
    );
    if done == count {
        let _ = served.events.send(Event::AllFetched);
    }
    (
        [
            (header::CONTENT_TYPE, mime.to_string()),
            (header::CACHE_CONTROL, "max-age=1800".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename={name}"),
            ),
        ],
        bytes.clone(),
    )
        .into_response()
}

/// `POST /content-transfer-progress`: the app's `ContentTransferProgress` JSON. Like
/// the app, it needs `device_id` and `content_id` and answers with the same JSON.
async fn progress(
    State(served): State<Arc<Served>>,
    axum::extract::ConnectInfo(crate::thumbnail::Peer(peer)): axum::extract::ConnectInfo<
        crate::thumbnail::Peer,
    >,
    body: String,
) -> Response {
    // Only the display being sent to reports on this content: anything else could
    // fake a failure, or a success before anything was downloaded
    let from = peer.ip().to_canonical();
    if served.display.is_some_and(|ip| ip != from) {
        crate::say_err!("⚠️  Ignored a progress report from {from}: not the display");
        return (StatusCode::FORBIDDEN, "Not the display").into_response();
    }
    let Ok(report) = serde_json::from_str::<serde_json::Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid progress report").into_response();
    };
    let text = |key: &str| report[key].as_str().unwrap_or_default().to_string();
    if text("device_id").is_empty() || text("content_id").is_empty() {
        return (StatusCode::BAD_REQUEST, "Missing device_id or content_id").into_response();
    }
    // The app keys reports by (device, content id): one about other content isn't ours
    if text("content_id") != served.content_id {
        crate::say_err!(
            "⚠️  Ignored a progress report about other content ({})",
            text("content_id")
        );
        return (StatusCode::CONFLICT, "Not the content being sent").into_response();
    }
    let status = text("status");
    let image = &report["current_image_status"];
    crate::say!(
        "📶 The display reports: {status}{}{}",
        report["progress"]
            .as_i64()
            .map(|p| format!(" {p} %"))
            .unwrap_or_default(),
        image["image_name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(|n| format!(" ({n}: {})", image["status"].as_str().unwrap_or_default()))
            .unwrap_or_default()
    );
    let message = Some(text("error_message")).filter(|m| !m.is_empty());
    let _ = served.events.send(Event::Report(status, message));
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

#[cfg(test)]
mod tests {
    /// Serve the progress route for content `CID` sent to `display`; returns its URL
    /// and the reports that got through
    async fn progress_server(
        display: &str,
    ) -> (String, tokio::sync::mpsc::UnboundedReceiver<super::Event>) {
        let (events, rx) = tokio::sync::mpsc::unbounded_channel();
        let served = std::sync::Arc::new(super::Served {
            content_id: "CID".into(),
            display: Some(display.parse().unwrap()),
            manifest: String::new(),
            what: "image",
            images: vec![],
            fetched: std::sync::Mutex::new(vec![]),
            events,
        });
        let app = axum::Router::new()
            .route(
                "/content-transfer-progress",
                axum::routing::post(super::progress),
            )
            .with_state(served);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/content-transfer-progress",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<crate::thumbnail::Peer>(),
            )
            .await
            .unwrap();
        });
        (url, rx)
    }

    fn report(content_id: &str, status: &str) -> serde_json::Value {
        serde_json::json!({ "device_id": "SN1", "content_id": content_id, "status": status })
    }

    #[tokio::test]
    async fn only_the_display_reports_on_the_content_being_sent() {
        let c = reqwest::Client::new();
        // From another machine than the display: ignored
        let (url, mut rx) = progress_server("192.0.2.1").await;
        let r = c
            .post(&url)
            .json(&report("CID", "Failed"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN);
        assert!(
            rx.try_recv().is_err(),
            "a fake failure doesn't stop the push"
        );

        // From the display: about other content, ignored; about this one, taken
        let (url, mut rx) = progress_server("127.0.0.1").await;
        let r = c
            .post(&url)
            .json(&report("OTHER", "Successful"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
        assert!(rx.try_recv().is_err());
        let r = c
            .post(&url)
            .json(&report("CID", "Successful"))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        assert!(matches!(rx.try_recv(), Ok(super::Event::Report(s, _)) if s == "Successful"));
    }

    use super::*;

    #[test]
    fn only_failed_and_cancelled_end_a_transfer_badly() {
        for ok in [
            "Pending",
            "Downloading",
            "PreparingShowImage",
            "Successful",
            "Initializing",
            "Unknown",
        ] {
            assert!(failure(ok, None).is_none(), "{ok}");
        }
        assert_eq!(
            failure("Failed", Some("disk full".into())).unwrap(),
            "the display reported the transfer as failed: disk full"
        );
        assert_eq!(
            failure("Cancelled", None).unwrap(),
            "the display reported the transfer as cancelled"
        );
    }
}
