//! `emdx thumbnail`: ask a display for a thumbnail of whatever it is showing.
//!
//! The ePaper app never pulls a thumbnail: it sends the display a callback URL
//! (MDC `0xC7` sub `0x54`) and the display `POST`s a `multipart/form-data` upload
//! back to it. This command runs that receiver, sends the request, and saves the
//! image.

use std::{path::PathBuf, time::Duration};

use anyhow::{bail, Context, Result};
use clap::Args;
use serde_json::json;

use emdx_controller::{
    local_ip,
    mdc::{content_player, Device, DEFAULT_CONNECT_TIMEOUT},
    thumbnail::{self, Upload},
};

use crate::{
    config::{self, CliConfig},
    label, DeviceArgs,
};

#[derive(Args, Debug)]
pub(crate) struct ThumbnailArgs {
    #[command(flatten)]
    pub device: DeviceArgs,
    /// Folder to save thumbnails in (default: <settings folder>/thumbnails)
    #[arg(short, long)]
    pub out: Option<PathBuf>,
    /// Local IP the display should upload to (default: auto)
    #[arg(long)]
    pub local_ip: Option<String>,
    /// Port for the upload receiver (default: the ePaper app's own, 6869, or 6868 with
    /// --plain-http)
    #[arg(long)]
    pub port: Option<u16>,
    /// Receive the upload over plain HTTP (port 6868) instead of HTTPS, like the app with
    /// its "Secure Mobile CMS" setting off. A display set up normally never uploads over
    /// plain HTTP: it only answers the HTTPS callback, with the certificate pushed first.
    #[arg(long)]
    pub plain_http: bool,
    /// HTTPS, now the default (kept so older commands still work)
    #[arg(long, hide = true, conflicts_with = "plain_http")]
    pub secure: bool,
    /// Close the MDC session as soon as the display acknowledges, instead of keeping
    /// it open until the upload arrives (the app keeps its socket open)
    #[arg(long)]
    pub no_hold: bool,
    /// Seconds to wait for the display to upload (default: 45; with --listen-only, no limit)
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Keep listening for later uploads: a panel uploads again whenever its content changes
    #[arg(long)]
    pub watch: bool,
    /// Only listen for uploads; don't connect to the display or send the request
    #[arg(long)]
    pub listen_only: bool,
    /// Don't send a Wake-on-LAN packet first
    #[arg(long)]
    pub no_wake: bool,
    /// Rotate the saved image. `auto` turns it upright from the display's
    /// orientation (the panel sends portrait screens sideways)
    #[arg(long, value_enum, default_value = "auto")]
    pub rotate: RotateArg,
    /// Print the multipart fields the panel sent, as JSON
    #[arg(long)]
    pub json: bool,
    /// Open the saved thumbnail with the desktop's viewer
    #[arg(long)]
    pub open: bool,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum RotateArg {
    /// Upright, from the display's orientation
    Auto,
    /// Save it exactly as the display sent it
    None,
    /// 90° clockwise, like the ePaper app does for portrait panels
    #[value(name = "90")]
    Clockwise90,
    #[value(name = "180")]
    Half,
    /// 90° counter-clockwise
    #[value(name = "270")]
    CounterClockwise90,
}

impl RotateArg {
    /// Fixed rotation, `None` for `auto`
    fn degrees(self) -> Option<u16> {
        Some(match self {
            Self::Auto => return None,
            Self::None => 0,
            Self::Clockwise90 => 90,
            Self::Half => 180,
            Self::CounterClockwise90 => 270,
        })
    }
}

pub(crate) async fn run(
    args: ThumbnailArgs,
    display: Option<&str>,
    saved: &CliConfig,
) -> Result<()> {
    // The default folder is owner-only; one given with --out is left as it is
    let out_dir = match &args.out {
        Some(p) => {
            std::fs::create_dir_all(p)
                .with_context(|| format!("creating the thumbnail folder {}", p.display()))?;
            p.clone()
        }
        None => {
            let dir = thumbnail::default_out_dir(&config::default_path()?);
            thumbnail::create_private_dir(&dir)?;
            dir
        }
    };

    // --listen-only never opens the MDC socket, so it needs no display at all
    let device = match args.listen_only {
        true => None,
        false => Some(args.device.target(display, saved)?),
    };
    // Awake (woken and waited for, like other commands) and at its current address,
    // before the receiver works out the address it reaches us at
    let device = match device {
        Some(d) if !args.no_wake => Some(crate::settings::reach(&d).await?),
        other => other,
    };

    let local_ip = match &args.local_ip {
        Some(ip) => ip.clone(),
        None => local_ip::get_local_ip(device.as_ref().map(|d| d.host.as_str())),
    };
    if local_ip.is_empty() {
        bail!("Could not determine a local IP address; pass --local-ip");
    }

    // Like the app (and every other part of emdx): push our certificate (MDC 0xD2/0x20)
    // and take the upload over HTTPS
    let mut endpoint = match !args.plain_http {
        true => {
            let port = args.port.unwrap_or(thumbnail::SECURE_PORT);
            thumbnail::Endpoint::start_secure(&local_ip, port, &out_dir).await?
        }
        false => {
            let port = args.port.unwrap_or(thumbnail::NON_SECURE_PORT);
            thumbnail::Endpoint::start(&local_ip, port, &out_dir).await?
        }
    };
    // Only from the display asked (any display with --listen-only)
    if let Some(device) = &device {
        let host = device.host.clone();
        endpoint.accept_from(std::sync::Arc::new(move |ip| config::host_is(&host, ip)));
    }
    let url = match &device {
        Some(d) => endpoint.url_for(&d.host),
        None => endpoint.url.clone(),
    };
    emdx_controller::say!("📥 Waiting for an upload at {url}");

    // --listen-only waits for the display to upload by itself, which may take a while
    let timeout = match (args.timeout, args.listen_only) {
        (Some(secs), _) => Some(Duration::from_secs(secs.max(1))),
        (None, true) => None,
        (None, false) => Some(Duration::from_secs(45)),
    };
    // Uploaded while the MDC session was still open
    let mut early = None;
    // `--rotate auto`: 90° clockwise for portrait, as the ePaper app does
    let mut degrees = args.rotate.degrees().unwrap_or(0);
    let auto = args.rotate.degrees().is_none();
    if let Some(device) = &device {
        emdx_controller::say!("🔄 Connecting to {}...", label(device));
        let url = url.clone();
        let cert_pem = endpoint.cert_pem.clone();
        let hold = !args.no_hold;
        let endpoint = &mut endpoint;
        let degrees = &mut degrees;
        early = Device::new(&device.host, &device.pin)
            .with_session(DEFAULT_CONNECT_TIMEOUT, async |s| {
                // Only a hint: the upload reports the player too
                if let Ok(p) = s.content_player().await {
                    let name = content_player::name(p).unwrap_or("unknown");
                    emdx_controller::say!("   Content player: {name} ({p})");
                }
                if auto {
                    let portrait = s.portrait().await.unwrap_or(false);
                    *degrees = if portrait { 90 } else { 0 };
                }
                if let Some(pem) = &cert_pem {
                    s.push_cms_cert(pem).await?;
                    emdx_controller::say!("🔐 The display accepted our certificate");
                }
                match s.request_thumbnail(&url).await? {
                    Some(echo) if echo == url => {
                        emdx_controller::say!("✅ The display stored the callback URL")
                    }
                    Some(text) => emdx_controller::say!("✅ The display answered: {text}"),
                    None => emdx_controller::say!("✅ The display acknowledged the request"),
                }
                if !hold {
                    return Ok(None);
                }
                emdx_controller::say!(
                    "⏳ Keeping the MDC session open until the upload arrives..."
                );
                let _waiting = emdx_controller::log::wait_spinner(timeout);
                Ok(Some(endpoint.wait(timeout.unwrap_or(Duration::MAX)).await))
            })
            .await
            .with_context(|| {
                format!(
                    "asking {} for a thumbnail (is it awake? try `emdx wake`)",
                    label(device)
                )
            })?;
    }

    let mut first = true;
    loop {
        let upload = if let Some(result) = early.take() {
            result?
        } else if let (true, Some(timeout)) = (first, timeout) {
            let _waiting = emdx_controller::log::wait_spinner(Some(timeout));
            endpoint.wait(timeout).await?
        } else {
            let _waiting = emdx_controller::log::wait_spinner(None);
            endpoint
                .next()
                .await
                .context("the upload receiver stopped")?
        };
        first = false;
        report(upload, degrees, args.json, args.open).await?;
        if !args.watch {
            break;
        }
        emdx_controller::say!("\n📥 Waiting for the next upload (Ctrl-C to stop)...");
    }
    endpoint.shutdown();
    Ok(())
}

async fn report(upload: Upload, degrees: u16, as_json: bool, open: bool) -> Result<()> {
    // Progress only: stdout holds nothing but the saved path (or the JSON)
    emdx_controller::say!("");
    for line in upload.summary() {
        emdx_controller::say!("   {line}");
    }
    let mut upload = upload;
    let saved_at = upload.rotate_saved(degrees).await?;
    if degrees != 0 {
        emdx_controller::say!("🔃 Turned {degrees}°");
    }
    // The command's own output, on stdout for scripts: the saved file, or with --json
    // the fields the display sent plus that file
    if as_json {
        let mut fields = upload.metadata_json();
        fields["saved"] = json!(saved_at.display().to_string());
        println!("{}", serde_json::to_string_pretty(&fields)?);
    } else {
        println!("{}", saved_at.display());
    }

    if open {
        // Never the uploaded file itself: whoever sent it chose its type (it could be a
        // page or a document). A JPEG made from its pixels, or nothing.
        let viewed = std::fs::read(&saved_at)
            .context("reading the thumbnail")
            .and_then(|bytes| {
                emdx_controller::imaging::normalize_jpeg(
                    &bytes,
                    emdx_controller::imaging::QUALITY_DEFAULT,
                )
            })
            .and_then(|jpeg| {
                // In the temporary folder: the thumbnails folder keeps only the
                // current thumbnail of each display
                let stem = saved_at.file_stem().unwrap_or_default().to_string_lossy();
                let path = std::env::temp_dir().join(format!("emdx-{stem}.jpg"));
                std::fs::write(&path, jpeg)?;
                Ok(path)
            });
        match viewed {
            Ok(path) => {
                if let Err(e) = open_in_viewer(&path) {
                    emdx_controller::say_err!("   (couldn't open it: {e:#})");
                }
            }
            Err(e) => emdx_controller::say_err!("   (not opened, not an image: {e:#})"),
        }
    }
    Ok(())
}

/// Hand the file to the desktop's viewer: whatever `EMDX_OPENER` says, else
/// `xdg-open` on Linux, the default app for JPEG files on Windows.
fn open_in_viewer(path: &std::path::Path) -> Result<()> {
    let Some(command_line) = std::env::var("EMDX_OPENER")
        .ok()
        .filter(|s| !s.trim().is_empty())
    else {
        return open_with_default_app(path);
    };
    run_viewer(&command_line, path)
}

#[cfg(not(windows))]
fn open_with_default_app(path: &std::path::Path) -> Result<()> {
    run_viewer("xdg-open", path)
}

/// Like double-clicking the file in Explorer (ShellExecute "open"): returns once the
/// viewer has started
#[cfg(windows)]
fn open_with_default_app(path: &std::path::Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let file = wide(path.as_os_str());
    let verb = wide("open".as_ref());
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // Above 32 is success; below, an error code
    if result as usize <= 32 {
        bail!("Windows couldn't open it (error {})", result as usize);
    }
    Ok(())
}

/// Run `command_line` (a program and its arguments, split at spaces) on `path`,
/// and wait for it
fn run_viewer(command_line: &str, path: &std::path::Path) -> Result<()> {
    let mut words = command_line.split_whitespace();
    let program = words.next().context("EMDX_OPENER is empty")?;
    let mut child = std::process::Command::new(program)
        .args(words)
        .arg(path)
        .spawn()
        .context("starting the image viewer")?;
    let status = child.wait().context("waiting for the image viewer")?;
    if !status.success() {
        bail!("the image viewer exited with {status}");
    }
    Ok(())
}
