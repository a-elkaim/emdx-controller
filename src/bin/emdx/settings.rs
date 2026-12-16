//! Display settings and maintenance commands over MDC (from the ePaper app's
//! device page): sleep time, daily refresh, network standby, storage.

use std::{io::IsTerminal, time::Duration};

use anyhow::{bail, Context, Result};

use emdx_controller::{
    cms, local_ip,
    mdc::{self, Device, Session, SleepTime, StorageKind, DEFAULT_CONNECT_TIMEOUT},
    thumbnail, wol,
};

use crate::{
    config::Target,
    label,
    setup::{confirm, Terminal},
};

/// How long a display woken with Wake-on-LAN gets to answer, and how often it is tried
const WAKE_PATIENCE: Duration = Duration::from_secs(45);
const WAKE_POLL: Duration = Duration::from_secs(3);

/// Connect, first making sure the display answers ([`reach`]: Wake-on-LAN, then a
/// search of the network when it doesn't).
pub(crate) async fn connect(device: &Target) -> Result<Session> {
    connect_at(device).await.map(|(s, _)| s)
}

/// [`connect`], also giving the address it reached the display at (it may have
/// found it at a new one).
pub(crate) async fn connect_at(device: &Target) -> Result<(Session, String)> {
    emdx_controller::say!("🔄 Connecting to {}...", label(device));
    let t = reach(device).await?;
    // Just woken, its port can open a moment before it answers MDC
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(WAKE_POLL).await;
        }
        match Device::new(&t.host, &t.pin)
            .connect(DEFAULT_CONNECT_TIMEOUT)
            .await
        {
            Ok(s) => return Ok((s, t.host)),
            // Refusing the PIN: retrying would only count more wrong PINs towards
            // the lockout
            Err(mdc::MdcError::AuthFailed(why)) => return Err(login_failed(why)),
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow::Error::new(last.expect("tried at least once"))
        .context(format!("{} is on the network but MDC didn't answer", t.host)))
}

/// Whether the display's MDC port answers; the reason when it doesn't
async fn answers(host: &str) -> std::result::Result<(), String> {
    match tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect((host, mdc::DEFAULT_PORT)),
    )
    .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("no answer within 3 seconds".into()),
    }
}

/// Make sure the display answers before talking to it. When it doesn't at its
/// address: wake it with Wake-on-LAN (it drops off the network while asleep), then
/// look for it on the network by its MAC (the router may have given it a new
/// address, which is saved). Returns it with the address it answers at.
///
/// A saved display without a MAC gets it from the ARP cache when it can, and once
/// reached, its MAC is saved for next time.
pub(crate) async fn reach(device: &Target) -> Result<Target> {
    let mut t = device.clone();
    let first = match answers(&t.host).await {
        Ok(()) => {
            learn_mac(&mut t).await;
            return Ok(t);
        }
        Err(e) => e,
    };
    if t.mac.is_none() {
        learn_mac(&mut t).await;
    }
    let Some(mac) = t.mac.clone() else {
        return Err(no_mac(&t, &first).await);
    };
    emdx_controller::say!("💤 No answer at {} ({first}); waking it with Wake-on-LAN...", t.host);
    let _waiting = emdx_controller::log::wait_spinner(Some(WAKE_PATIENCE));
    let deadline = tokio::time::Instant::now() + WAKE_PATIENCE;
    wol::wake(&mac, Some(&t.host)).await?;
    let mut tries = 0;
    loop {
        tokio::time::sleep(WAKE_POLL).await;
        tries += 1;
        let last = match answers(&t.host).await {
            Ok(()) => {
                emdx_controller::say!("✅ {} answers", label(&t));
                return Ok(t);
            }
            Err(e) => e,
        };
        // Awake at a new address? Looked for right after the first tries, then
        // every third one
        if tries % 3 == 2 {
            if let Some(moved) = find_moved(&t).await {
                t.host = moved;
                if answers(&t.host).await.is_ok() {
                    return Ok(t);
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "{} didn't answer within {} seconds of Wake-on-LAN ({last}). It may be in \
                 deep sleep mode or asleep on the wired network (Wake-on-LAN can't wake it there: \
                 press its power button), off, or on another network.",
                label(&t),
                WAKE_PATIENCE.as_secs()
            );
        }
        emdx_controller::say!("   still no answer ({last}), retrying...");
    }
}

/// No MAC: emdx can neither wake the display nor recognize it at another address.
/// Show what answers on the network, so the user can tell which one it is.
async fn no_mac(t: &Target, first: &str) -> anyhow::Error {
    let what = format!(
        "{} didn't answer ({first}), and no MAC address is saved for it, so emdx can't \
         wake it (Wake-on-LAN) or recognize it at another address",
        label(t)
    );
    emdx_controller::say!("🔍 {what}. Looking for displays on the network...");
    let waiting = emdx_controller::log::wait_spinner(Some(Duration::from_secs(3)));
    let found = emdx_controller::discovery::discover(Duration::from_secs(3), |_| {})
        .await
        .unwrap_or_default();
    drop(waiting);
    let name = t.name.as_deref().unwrap_or("<name>");
    if found.is_empty() {
        return anyhow::anyhow!(
            "{what}.\n   No display answered on the network: it is probably asleep. Wake it \
             with its power button, then save it again so its MAC is kept: \
             `emdx add {name} --host <its address> --display-pin …`"
        );
    }
    for d in &found {
        emdx_controller::say!(
            "   {} at {}{}",
            d.name,
            d.host,
            d.mac.as_deref().map(|m| format!(" (MAC {m})")).unwrap_or_default()
        );
    }
    anyhow::anyhow!(
        "{what}.\n   If one of the displays above is it, save it again so its address and \
         MAC are kept: `emdx add {name} --host <its address> --display-pin …`"
    )
}

/// A saved display without a MAC: take it from the ARP cache (the display answered,
/// or did recently) and save it, so it can be woken and followed from now on.
async fn learn_mac(t: &mut Target) {
    if t.mac.is_some() {
        return;
    }
    let (Some(name), Some(mac)) = (
        t.name.clone(),
        emdx_controller::discovery::lookup_mac(&t.host).await,
    ) else {
        return;
    };
    t.mac = Some(mac.clone());
    let saved = crate::config::default_path().and_then(|path| {
        crate::config::update(&path, |cfg| {
            if let Some(e) = cfg.displays.get_mut(&name) {
                if e.mac.is_none() && e.host == t.host {
                    e.mac = Some(mac.clone());
                }
            }
            anyhow::Ok(())
        })
    });
    match saved {
        Ok(()) => emdx_controller::say!("🔎 Saved the MAC address of \"{name}\": {mac}"),
        Err(e) => emdx_controller::say_err!("⚠️  Couldn't save the MAC address: {e:#}"),
    }
}

/// Search the network for a saved display by its MAC. When it answers at another
/// address, every saved display found at a new address is updated (and saved), and
/// this one's new address is returned.
async fn find_moved(device: &Target) -> Option<String> {
    let name = device.name.as_deref()?;
    emdx_controller::say!("🔍 Looking for {name} on the network by its MAC...");
    let waiting = emdx_controller::log::wait_spinner(Some(Duration::from_secs(3)));
    let found = emdx_controller::discovery::discover(Duration::from_secs(3), |_| {})
        .await
        .ok()?;
    drop(waiting);
    let path = crate::config::default_path().ok()?;
    // Read and written in one go: a change saved meanwhile (from another request) is
    // kept
    let moved = crate::config::update(&path, |cfg| {
        anyhow::Ok(
            cfg.relocate_by_mac(
                found
                    .iter()
                    .filter_map(|d| Some((d.mac.as_deref()?, d.host.as_str()))),
            ),
        )
    });
    let moved = match moved {
        Ok(moved) => moved,
        Err(e) => {
            emdx_controller::say_err!("⚠️  Couldn't save the new address: {e:#}");
            return None;
        }
    };
    if moved.is_empty() {
        return None;
    }
    for m in &moved {
        emdx_controller::say!(
            "📍 \"{}\" answered at {} (was {}): saved address updated",
            m.name,
            m.to,
            m.from
        );
    }
    moved.into_iter().find(|m| m.name == name).map(|m| m.to)
}

/// A refused login, with what to do about it. The display answers `FAIL:0x01` for
/// a wrong PIN and `FAIL:0x02` ("Blocked") once too many wrong PINs were tried
/// (the app: "entering PIN more than 5 times"); it accepts logins again later.
pub(crate) fn login_failed(why: &str) -> anyhow::Error {
    let refusal = match why {
        "Blocked" => Some(LoginRefusal::Blocked),
        "Incorrect PIN" => Some(LoginRefusal::WrongPin),
        _ => None,
    };
    let message = login_failed_message(why);
    match refusal {
        // Reachable, but refusing us: the web UI says so instead of "unreachable"
        Some(kind) => anyhow::Error::new(LoginRefused { kind, message }),
        None => anyhow::anyhow!(message),
    }
}

/// Why the display refused a login
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginRefusal {
    WrongPin,
    /// Too many wrong PINs: it refuses logins for a while
    Blocked,
}

/// A display that answered but refused the PIN
#[derive(Debug)]
pub(crate) struct LoginRefused {
    pub(crate) kind: LoginRefusal,
    message: String,
}

impl std::fmt::Display for LoginRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoginRefused {}

fn login_failed_message(why: &str) -> String {
    match why {
        "Blocked" => "MDC login failed: Blocked. The display refuses logins after too many \
             wrong PINs; wait a while before trying again (each new try with a wrong PIN counts \
             too), and check the saved PIN (`emdx displays`, or EMDX Settings in `emdx serve`)"
            .to_string(),
        "Incorrect PIN" => "MDC login failed: wrong PIN. Check the saved PIN (`emdx displays`, \
             or EMDX Settings in `emdx serve`); after about 5 wrong PINs the display blocks logins"
            .to_string(),
        other => format!("MDC login failed: {other}"),
    }
}

/// How to put a display in pairing mode by hand (shown when none is found).
#[cfg_attr(not(feature = "ble"), allow(dead_code))] // only the Bluetooth setup
pub(crate) const PAIRING_MODE_HELP: &str = "To put the display in pairing mode, press the \
    Bluetooth button on the back of the screen: the LED blinks blue. If nothing happens, the \
    display is asleep: press its power button first (the LED turns green while it wakes up), \
    then press the Bluetooth button; the LED should blink blue.";

/// Make a configured display advertise for Bluetooth setup (the app's "Pairing Mode").
/// The value the app sends to turn pairing mode on (`emdx pairing-mode --value`)
pub(crate) const PAIRING_MODE_VALUE: u16 = 2000;

pub(crate) async fn pairing_mode(device: &Target, value: u16) -> Result<()> {
    let mut s = connect(device).await?;
    s.turn_on_ble(value).await?;
    s.close().await;
    println!("✅ Pairing mode on: the display's LED should blink blue.");
    println!("   Set it up again with `emdx setup` (or \"Set up a new display\" in `emdx serve`).");
    Ok(())
}

/// The name the factory reset notice is sent under: a thumbnail with this content
/// name proves the display shows it
pub(crate) const RESET_NOTICE_NAME: &str = "emdx factory reset";

/// Tells what a display shows right now, from a thumbnail it uploads: the CLI runs
/// its own receiver, `emdx serve` uses the one it always runs.
#[allow(async_fn_in_trait)]
pub(crate) trait ScreenCheck {
    /// Ask for a thumbnail now: the content name of what the display shows (`None`
    /// when it gives none). It answers as soon as it has switched content, before the
    /// e-paper has finished drawing it.
    async fn showing(&mut self, device: &Target) -> Result<Option<String>>;
    /// The next thumbnail the display sends **on its own**, which it does once it has
    /// drawn new content: its content name, or `None` if nothing came within `wait`.
    async fn next_drawn(&mut self, device: &Target, wait: Duration) -> Result<Option<String>>;
}

/// [`ScreenCheck`] for the command line: a receiver of its own, on a spare port when
/// `emdx serve` already has the usual one.
pub(crate) struct ThumbnailCheck(thumbnail::Endpoint);

impl ThumbnailCheck {
    pub(crate) async fn start(device: &Target) -> Result<Self> {
        let local_ip = local_ip::get_local_ip(Some(&device.host));
        if local_ip.is_empty() {
            bail!("could not determine this computer's local IP address");
        }
        let dir = thumbnail::default_out_dir(&crate::config::default_path()?);
        std::fs::create_dir_all(&dir)?;
        let endpoint =
            thumbnail::Endpoint::start_secure(&local_ip, thumbnail::SECURE_PORT, &dir).await?;
        // Only this display may upload
        let host = device.host.clone();
        endpoint.accept_from(std::sync::Arc::new(move |ip| {
            crate::config::host_is(&host, ip)
        }));
        Ok(ThumbnailCheck(endpoint))
    }

    pub(crate) fn stop(self) {
        self.0.shutdown();
    }
}

impl ScreenCheck for ThumbnailCheck {
    async fn showing(&mut self, device: &Target) -> Result<Option<String>> {
        let (url, pem) = (self.0.url_for(&device.host), self.0.cert_pem.clone());
        let mut s = connect(device).await?;
        let asked: Result<()> = async {
            if let Some(pem) = &pem {
                s.push_cms_cert(pem).await?;
            }
            s.request_thumbnail(&url).await?;
            Ok(())
        }
        .await;
        // The session stays open until the upload arrives, like the app's socket
        let upload = match asked {
            Ok(()) => self.0.wait(THUMBNAIL_WAIT).await,
            Err(e) => Err(e),
        };
        s.close().await;
        Ok(upload?.content_name)
    }

    async fn next_drawn(&mut self, _: &Target, wait: Duration) -> Result<Option<String>> {
        // The display keeps the callback URL it was given: its own uploads come here too
        Ok(self
            .0
            .wait(wait)
            .await
            .ok()
            .map(|u| u.content_name.unwrap_or_default()))
    }
}

/// How long one thumbnail request waits for the upload
pub(crate) const THUMBNAIL_WAIT: Duration = Duration::from_secs(20);
/// How long to wait for the notice to be on screen
#[derive(Debug, Clone, Copy)]
struct NoticeTiming {
    /// Until giving up (and not resetting)
    timeout: Duration,
    /// After it has switched to the notice: how long to wait for the thumbnail it
    /// sends on its own once the notice is drawn
    drawn: Duration,
    /// After that: the e-paper is still refreshing (a reset sent now stops the
    /// refresh half-way, seen on an EM32DX), so it gets this long to finish
    settle: Duration,
    /// A display that can't upload thumbnails: the time an e-paper redraw takes
    unconfirmed: Duration,
    /// Between two thumbnail requests
    every: Duration,
}

impl Default for NoticeTiming {
    fn default() -> Self {
        NoticeTiming {
            timeout: Duration::from_secs(150),
            drawn: Duration::from_secs(60),
            settle: Duration::from_secs(30),
            unconfirmed: Duration::from_secs(30),
            every: Duration::from_secs(5),
        }
    }
}

/// The notice drawn on the display before it is factory reset. After the reset the
/// e-paper keeps the last image until its power button is pressed, so this one says
/// what to do.
fn reset_notice(device: &Target, portrait: bool) -> Result<Vec<u8>> {
    let name = device.name.clone().unwrap_or_else(|| device.host.clone());
    emdx_controller::placeholder::render_notice_jpeg(
        "Factory reset",
        Some(&name),
        &[
            "This display is being reset to its factory settings: its network, PIN, \
             content and settings are erased.",
            "Wait one minute, then press its power button once.",
            "The setup screen then appears, with a QR code and a new pairing PIN to set it \
             up again.",
        ],
        emdx_controller::imaging::screen_frame(portrait),
    )
}

/// Wait until `check` sees the notice on the display.
async fn wait_for_notice(
    device: &Target,
    check: &mut impl ScreenCheck,
    timing: NoticeTiming,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timing.timeout;
    let mut last;
    loop {
        match check.showing(device).await {
            Ok(Some(name)) if name == RESET_NOTICE_NAME => {
                // Switched, not drawn yet: a reset now interrupts the drawing (seen on
                // an EM32DX: its own thumbnail of the notice came 10 s later)
                emdx_controller::say!(
                    "✅ The display switched to the notice; waiting for it to finish drawing..."
                );
                let started = tokio::time::Instant::now();
                loop {
                    let left = timing.drawn.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        emdx_controller::say!(
                            "⏳ No word from the display after {} s: it has drawn it by now",
                            timing.drawn.as_secs()
                        );
                        break;
                    }
                    // Another name is an older upload: keep waiting
                    if let Ok(Some(name)) = check.next_drawn(device, left).await {
                        if name == RESET_NOTICE_NAME {
                            emdx_controller::say!("✅ The display has drawn the notice");
                            break;
                        }
                    }
                }
                emdx_controller::say!(
                    "⏳ Letting the screen finish refreshing ({} s) before the reset...",
                    timing.settle.as_secs()
                );
                tokio::time::sleep(timing.settle).await;
                return Ok(());
            }
            Ok(other) => {
                last = format!(
                    "it still showed {}",
                    other.as_deref().unwrap_or("something else")
                )
            }
            // It refuses thumbnails altogether: give the redraw its usual time
            Err(e)
                if matches!(
                    e.downcast_ref::<mdc::MdcError>(),
                    Some(mdc::MdcError::Nak { .. })
                ) =>
            {
                emdx_controller::say!(
                    "⏳ The display can't send what it shows; giving it {} s to draw the notice...",
                    timing.unconfirmed.as_secs()
                );
                tokio::time::sleep(timing.unconfirmed).await;
                return Ok(());
            }
            Err(e) => last = format!("{e:#}"),
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "the display didn't show the factory reset notice within {} s ({last}), so it \
                 was not reset",
                timing.timeout.as_secs()
            );
        }
        tokio::time::sleep(timing.every).await;
    }
}

/// What the display does when it is forgotten: a full factory reset through its
/// factory menu (item "Factory Reset", as the ePaper app's developer menu sends it).
/// Network, display PIN, content and settings are erased and it goes back to its
/// setup screen, with a new pairing PIN. Returns sentences describing it.
///
/// After the reset the e-paper keeps its last image until its power button is pressed
/// (seen on an EM32DX, S-RSEDWWC-1130.7), and only the setup screen shows the new
/// pairing PIN. So it first shows a notice saying so, waits until `check` sees that
/// notice on the display, and only then resets it. A display without that menu item
/// gets the app's "Reset All" instead (content and settings only, see
/// [`FACTORY_RESET_HELP`]).
pub(crate) async fn forget_on_display(
    device: &Target,
    check: &mut impl ScreenCheck,
) -> Result<Vec<String>> {
    // Awake, so it draws the notice (asleep with network standby on, it still answers)
    if let Some(mac) = &device.mac {
        emdx_controller::say!("⏰ Waking {} (Wake-on-LAN)...", label(device));
        wol::wake(mac, Some(&device.host)).await?;
        tokio::time::sleep(WAKE_BEFORE_RESET).await;
    }
    let mut s = connect(device).await?;
    let has_reset = s.factory_menu_items().await.is_ok_and(|items| {
        items
            .iter()
            .any(|(_, name, kind)| name.eq_ignore_ascii_case("Factory Reset") && *kind == 2)
    });
    if !has_reset {
        // No full reset over the network on this display: the app's "Reset All"
        let confirmed = s.reset(mdc::ResetKind::All).await;
        s.close().await;
        return Ok(vec![
            if confirmed? {
                "Settings put back to their defaults and user content deleted (the app's \"Reset All\"; this display has no full factory reset over the network).".to_string()
            } else {
                "\"Reset All\" sent (the display restarted before confirming): settings back to their defaults, user content deleted.".to_string()
            },
            FACTORY_RESET_HELP.to_string(),
        ]);
    }
    let portrait = s.portrait().await.unwrap_or(true);
    s.close().await;

    // 1. The notice, while the display can still show things
    emdx_controller::say!(
        "🖼  Showing the factory reset notice on {}...",
        label(device)
    );
    let local_ip = local_ip::get_local_ip(Some(&device.host));
    if local_ip.is_empty() {
        bail!("could not determine this computer's local IP address");
    }
    let image = cms::Image {
        bytes: reset_notice(device, portrait)?,
        ext: "jpg".into(),
    };
    cms::send_image(
        &Device::new(&device.host, &device.pin),
        &local_ip,
        image,
        RESET_NOTICE_NAME,
    )
    .await
    .context("showing the factory reset notice (the display was not reset)")?;

    // 2. Only once it is on screen
    emdx_controller::say!("⏳ Waiting for the display to show the notice...");
    let waiting = emdx_controller::log::wait_spinner(None);
    let shown = wait_for_notice(device, check, NoticeTiming::default()).await;
    drop(waiting);
    shown?;

    // 3. The reset
    emdx_controller::say!("🏭 Factory reset...");
    let mut s = connect(device).await?;
    let reset = s.factory_reset().await;
    s.close().await;
    reset.context("sending the factory reset")?;
    // The app waits 1.5 s before forgetting it
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(vec![
        "Factory reset: its network, display PIN, content and settings are erased.".to_string(),
        SHOW_SETUP_SCREEN_HELP.to_string(),
    ])
}

/// How long a display is given to wake up before the notice is sent
const WAKE_BEFORE_RESET: Duration = Duration::from_secs(5);

/// The display shows the notice with these steps; the same, for whoever reads emdx
pub(crate) const SHOW_SETUP_SCREEN_HELP: &str = "The display shows a notice: wait one \
    minute, then press its power button once. The setup screen with the QR code and its new \
    pairing PIN appears; set it up again from there (`emdx setup`, or Set up a new display in \
    `emdx serve`).";

/// How to set a forgotten display up again when it could only be "Reset All": its
/// own factory reset brings back the setup screen (QR code and a new pairing PIN)
pub(crate) const FACTORY_RESET_HELP: &str = "To set it up again, factory reset it on the \
    display: hold its Bluetooth and Next buttons together for 5 seconds, then wait for the \
    setup screen with the QR code.";

/// `emdx factory-reset`: a factory reset of the display (see [`forget_on_display`]),
/// then the saved display removed.
pub(crate) async fn factory_reset(device: &Target, yes: bool) -> Result<()> {
    let name = device
        .name
        .as_deref()
        .context("factory-reset works on a saved display: pick one with -d <name>")?;
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("pass --yes to factory reset {name}");
        }
        println!(
            "The display is factory reset: its network, display PIN, content and settings are \
             erased and it goes back to its setup screen. It first shows a notice saying so, \
             and is reset once that is on screen; then someone has to press its power button. \
             It is removed from emdx. This can't be undone."
        );
        if !confirm(
            &mut Terminal,
            &format!("Factory reset {}?", label(device)),
            false,
        )? {
            println!("Nothing changed.");
            return Ok(());
        }
    }
    let lines = async {
        let mut check = ThumbnailCheck::start(device).await?;
        let lines = forget_on_display(device, &mut check).await;
        check.stop();
        lines
    }
    .await
    .with_context(|| {
        format!(
            "{name} was not factory reset and is still saved in emdx (if it can't be reached \
             any more, `emdx displays remove {name}` removes it from emdx only)"
        )
    })?;
    for line in lines {
        println!("✅ {line}");
    }
    let path = crate::config::default_path()?;
    crate::config::update(&path, |cfg| cfg.remove(name))?;
    println!("🗑  \"{name}\" was removed from emdx.");
    Ok(())
}

/// The app's "Reset Settings" (`settings`) and "Reset All" (`all`, factory reset).
pub(crate) async fn reset(device: &Target, kind: mdc::ResetKind, yes: bool) -> Result<()> {
    let (what, consequence) = match kind {
        mdc::ResetKind::Settings => (
            "reset the settings of",
            "The app describes it as \"Reset all device settings to default\". On an EM32DX the sleep \
             time (20 minutes) and the background colour (white) went back to their defaults, \
             about 30 seconds after the display acknowledged.",
        ),
        mdc::ResetKind::All => (
            "reset to default settings and delete the content of",
            "The app describes it as \"Restores a device to its factory settings\". On an EM32DX it \
             erased the stored content and reset some settings (content player back to USB, daily \
             refresh 01:00, sleep time 20 minutes, orientation portrait), but kept the network, the display PIN and the \"set up\" state, and \
             didn't enter pairing mode."),
    };
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("pass --yes to {what} the display");
        }
        println!("{consequence}");
        if !confirm(
            &mut Terminal,
            &format!("Really {what} {}?", label(device)),
            false,
        )? {
            println!("Nothing was reset.");
            return Ok(());
        }
    }
    let mut s = connect(device).await?;
    let confirmed = s.reset(kind).await?;
    s.close().await;
    println!(
        "{}",
        if confirmed {
            "✅ Reset sent and acknowledged"
        } else {
            "✅ Reset sent (the display restarted before confirming)"
        }
    );
    if kind == mdc::ResetKind::All {
        let name = device.name.as_deref().unwrap_or("<name>");
        println!(
            "   The content player is now USB: sending an image switches it back to mobile.\n   \
             To set it up again instead: `emdx -d {name} pairing-mode`, then `emdx setup` with \
             its display PIN as the pairing PIN."
        );
    }
    Ok(())
}

/// `off`, minutes (`45`, `45min`) or hours and minutes (`1:30`, `1h30`), from
/// 5 minutes to 23 h 59 min
pub(crate) fn parse_sleep_time(value: &str) -> Result<SleepTime> {
    let v = value.trim().to_ascii_lowercase().replace(' ', "");
    if v == "off" || v == "0" {
        return Ok(SleepTime::Off);
    }
    let bad = || {
        anyhow::anyhow!(
            "invalid sleep time {value:?}: off, minutes (45) or hours and minutes (1:30, 1h30), \
             from 5 minutes to 23:59"
        )
    };
    let minutes: u16 = match v.split_once([':', 'h']) {
        Some((h, m)) => {
            let h: u16 = h.parse().map_err(|_| bad())?;
            let m = m.trim_end_matches("min").trim_end_matches('m');
            let m: u16 = if m.is_empty() {
                0
            } else {
                m.parse().map_err(|_| bad())?
            };
            if m > 59 {
                return Err(bad());
            }
            // Checked: a huge hour count must be refused, not wrap around into a
            // small (wrong) sleep time
            h.checked_mul(60)
                .and_then(|h| h.checked_add(m))
                .ok_or_else(bad)?
        }
        None => v
            .trim_end_matches("min")
            .trim_end_matches('m')
            .parse()
            .map_err(|_| bad())?,
    };
    Ok(SleepTime::from_minutes(minutes)?)
}

pub(crate) async fn sleep_after_update(device: &Target, value: Option<&str>) -> Result<()> {
    let wanted = match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => None,
        Some(v) if v == "on" => Some(true),
        Some(v) if v == "off" => Some(false),
        Some(v) => bail!("invalid value {v:?} (on or off)"),
    };
    let mut s = connect(device).await?;
    // Set: say what the display acknowledged. Read right after the change, it can
    // still report the old value for a few seconds.
    let (on, sent) = match wanted {
        Some(on) => (on, s.set_immediate_sleep(on).await.map(drop)),
        None => match s.immediate_sleep().await {
            Ok(on) => (on, Ok(())),
            Err(e) => (false, Err(e)),
        },
    };
    s.close().await;
    sent?;
    println!(
        "{}Sleep right after a content update: {}",
        if wanted.is_some() { "✅ " } else { "" },
        if on {
            "on (sleeps as soon as new content is shown)"
        } else {
            "off (waits for the sleep time)"
        }
    );
    Ok(())
}

pub(crate) async fn sleep_time(device: &Target, value: Option<&str>) -> Result<()> {
    let wanted = value.map(parse_sleep_time).transpose()?;
    let mut s = connect(device).await?;
    if let Some(t) = wanted {
        if t == SleepTime::Off {
            ensure_plugged_in(&mut s).await?;
        }
        let sent = s.set_sleep_time(t).await;
        s.close().await;
        sent?;
        println!("✅ Sleep time: {t}");
        return Ok(());
    }
    let t = s.sleep_time().await;
    s.close().await;
    println!("Sleep time: {}", t?);
    Ok(())
}

/// `HH:MM` → `Some((h, m))`, `now` → `None`.
pub(crate) fn parse_refresh(value: &str) -> Result<Option<(u8, u8)>> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("now") {
        return Ok(None);
    }
    let (h, m) = v
        .split_once(':')
        .with_context(|| format!("invalid time {value:?} (HH:MM or now)"))?;
    let (h, m): (u8, u8) = (
        h.parse().context("invalid hour")?,
        m.parse().context("invalid minute")?,
    );
    if h > 23 || m > 59 {
        bail!("invalid time {value:?}");
    }
    Ok(Some((h, m)))
}

pub(crate) fn describe_refresh(r: &mdc::DailyRefresh) -> String {
    match r.next {
        Some((day, month)) => format!(
            "{:02}:{:02} (next on {day:02}/{month:02})",
            r.hour, r.minute
        ),
        None => format!("every day at {:02}:{:02}", r.hour, r.minute),
    }
}

pub(crate) async fn daily_refresh(device: &Target, value: Option<&str>) -> Result<()> {
    let wanted = value.map(parse_refresh).transpose()?;
    let mut s = connect(device).await?;
    match wanted {
        Some(None) => {
            s.set_daily_refresh(None).await?;
            println!("✅ Refreshing the screen now");
            return Ok(());
        }
        Some(Some((h, m))) => {
            let sent = s.set_daily_refresh(Some((h, m))).await;
            s.close().await;
            sent?;
            println!("✅ Screen protection time: every day at {h:02}:{m:02}");
            return Ok(());
        }
        None => {}
    }
    let r = s.daily_refresh().await;
    s.close().await;
    println!("Screen protection time: {}", describe_refresh(&r?));
    Ok(())
}

pub(crate) async fn network_standby(device: &Target, value: Option<&str>) -> Result<()> {
    let wanted = match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => None,
        Some(v) if v == "on" => Some(true),
        Some(v) if v == "off" => Some(false),
        Some(v) => bail!("invalid value {v:?} (on or off)"),
    };
    let mut s = connect(device).await?;
    // Set: say what the display acknowledged. Read right after the change, it can
    // still report the old value for a few seconds.
    let state = match wanted {
        Some(on) => s.set_network_standby(on).await.map(|()| on).map_err(Into::into),
        None => s
            .network_standby()
            .await
            .context("the display didn't report its network standby state"),
    };
    s.close().await;
    let state = state?;
    println!(
        "{}Network standby: {}",
        if wanted.is_some() { "✅ " } else { "" },
        if state { "on" } else { "off" }
    );
    if !state {
        println!("   Asleep, only its power button wakes it (Wake-on-LAN can't).");
    }
    Ok(())
}

/// The app's message when the display refuses the PoE+ command
pub(crate) const POE_UNAVAILABLE: &str = "Unable to control PoE+ on your device. Check your \
    PoE+ settings and make sure the PoE+ dongle is properly connected.";

/// Why PoE+ can't be turned on over a Wi-Fi connection
pub(crate) const POE_NEEDS_WIRED: &str = "the display is on Wi-Fi, and PoE+ needs the wired \
    network. Set it up again with the PoE+ network: put it in pairing mode (`emdx \
    pairing-mode`), then `emdx setup --poe-plus` (or Set up a new display in `emdx serve`).";

fn poe_error(e: mdc::MdcError) -> anyhow::Error {
    match e {
        mdc::MdcError::Nak { .. } => anyhow::anyhow!(POE_UNAVAILABLE),
        e => e.into(),
    }
}

/// What turning PoE+ on or off did
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoeChange {
    /// The state the display reports
    Now(bool),
    /// Turned off on the wired network, and the display dropped off the network
    /// before answering: its wired network went with PoE+, as expected
    OffAndGone,
}

/// Said when PoE+ off took the display off the network
pub(crate) const POE_OFF_GONE: &str = "PoE+ is off. The display dropped off the network \
    before answering, as expected: its wired network went with PoE+. To reach it again, press \
    the Bluetooth button on the back of the screen (the LED blinks blue) and set it up again \
    with its display PIN as the pairing PIN (no factory reset needed).";

/// The app's PoE+ switch (Power and energy saving → PoE+): turning it off is sent
/// as is; turning it on only on the wired network. On Wi-Fi the app instead sends
/// you to change the network over Bluetooth, choosing PoE+.
pub(crate) async fn apply_poe_plus(s: &mut Session, on: bool) -> Result<PoeChange> {
    let wired = s.wired().await.context("reading the network in use");
    if on && !*wired.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))? {
        bail!(POE_NEEDS_WIRED);
    }
    match s.set_poe_plus(on).await {
        Ok(state) => Ok(PoeChange::Now(state)),
        // Off on the wired network: the link can go before the answer does
        Err(mdc::MdcError::Timeout(_) | mdc::MdcError::Closed | mdc::MdcError::Io(_))
            if !on && matches!(wired, Ok(true)) =>
        {
            Ok(PoeChange::OffAndGone)
        }
        Err(e) => Err(poe_error(e)),
    }
}

/// Why turning PoE+ off on the wired network is confirmed first (the app doesn't ask)
pub(crate) const POE_OFF_WARNING: &str = "The display is on the wired network. With PoE+ \
    off it may lose its network connection: emdx can't tell over the network whether a Wi-Fi \
    network is saved on it to fall back to. If it can't be reached afterwards, press the \
    Bluetooth button on the back of the screen (the LED blinks blue) and run `emdx setup` \
    again with its display PIN as the pairing PIN (no factory reset needed).";

/// `emdx poe-plus [on|off]`. Turning it off while the display is on the wired
/// network is confirmed first (`--yes` skips the question).
pub(crate) async fn poe_plus(device: &Target, value: Option<&str>, yes: bool) -> Result<()> {
    let wanted = match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => None,
        Some(v) if v == "on" => Some(true),
        Some(v) if v == "off" => Some(false),
        Some(v) => bail!("invalid value {v:?} (on or off)"),
    };
    let mut s = connect(device).await?;
    // On Wi-Fi, PoE+ needs a new network setup over Bluetooth. Like the app, which
    // then puts the display in pairing mode and takes you through the setup: pairing
    // mode, then the setup itself, with everything it needs already known
    if wanted == Some(true) && std::io::stdin().is_terminal() {
        let wired = s.wired().await.context("reading the network in use");
        if matches!(wired, Ok(false)) {
            return poe_plus_from_wifi(device, s).await;
        }
    }
    if wanted == Some(false) && !yes {
        // Read first, then ask with the session closed: a display drops an idle
        // session while someone reads the question
        let checked = async {
            let on = s.poe_plus().await.map_err(poe_error)?;
            let wired = s.wired().await.context("reading the network in use")?;
            anyhow::Ok((on, wired))
        }
        .await;
        s.close().await;
        let (on, wired) = checked?;
        if on && wired {
            if !std::io::stdin().is_terminal() {
                bail!("{POE_OFF_WARNING}\nPass --yes to turn PoE+ off anyway.");
            }
            println!("⚠️  {POE_OFF_WARNING}");
            if !confirm(
                &mut Terminal,
                &format!("Turn PoE+ off on {}?", label(device)),
                false,
            )? {
                println!("Nothing changed.");
                return Ok(());
            }
        }
        s = connect(device).await?;
    }
    let result = async {
        let state = match wanted {
            Some(on) => match apply_poe_plus(&mut s, on).await? {
                PoeChange::Now(state) => state,
                PoeChange::OffAndGone => {
                    println!("✅ {POE_OFF_GONE}");
                    return Ok(());
                }
            },
            None => s.poe_plus().await.map_err(poe_error)?,
        };
        let network = match s.wired().await {
            Ok(true) => "wired",
            Ok(false) => "Wi-Fi",
            Err(_) => "unknown",
        };
        println!("PoE+: {}", if state { "on" } else { "off" });
        println!("Network: {network}");
        Ok(())
    }
    .await;
    s.close().await;
    result
}

/// `poe-plus on` for a display on Wi-Fi, in a terminal: pairing mode, then the setup
/// with PoE+, keeping everything else as it is (name, display PIN, settings, terms,
/// what it shows). The settings are read first and the setup sends them back
/// unchanged: only the network changes.
async fn poe_plus_from_wifi(device: &Target, mut s: Session) -> Result<()> {
    let current = async {
        let portrait = s.portrait().await?;
        let sleep_time = s.sleep_time().await?;
        let standby = s.network_standby().await;
        let refresh = s.daily_refresh().await?;
        let device_name = s.device_name().await.ok();
        let terms = s.terms().await.ok().and_then(|t| t.agreed);
        anyhow::Ok((portrait, sleep_time, standby, refresh, device_name, terms))
    }
    .await;
    s.close().await;
    let (portrait, sleep_time, standby, refresh, device_name, terms) =
        current.context("reading its settings, to keep them through the new setup")?;

    println!(
        "The display is on Wi-Fi, and PoE+ needs the wired network: it is set up again \
         over Bluetooth with PoE+, like the ePaper app does. Its name, display PIN and \
         settings stay as they are."
    );
    if !confirm(
        &mut Terminal,
        &format!("Put {} in pairing mode and set it up with PoE+?", label(device)),
        true,
    )? {
        println!("Nothing changed.");
        return Ok(());
    }
    let mut s = connect(device).await?;
    let sent = s.turn_on_ble(PAIRING_MODE_VALUE).await;
    s.close().await;
    sent?;
    println!("✅ Pairing mode on: the display's LED should blink blue.");
    crate::setup::Console::ask(
        &mut Terminal,
        "Plug the PoE+ dongle into the display's power USB port and its Ethernet cable \
         into a PoE+ switch or injector, then press Enter... ",
    )?;

    #[cfg(feature = "ble")]
    {
        // Recognized from an earlier setup: no need to pick it from a scan
        let address = device.name.as_deref().and_then(|name| {
            let path = crate::config::default_path().ok()?;
            crate::config::load(&path)
                .ok()?
                .displays
                .get(name)?
                .bluetooth
                .clone()
        });
        let args = crate::provision::ProvisionArgs {
            name: device.name.clone(),
            address,
            // Set up before: its pairing PIN is its display PIN, which it keeps
            pairing_pin: Some(device.pin.clone()),
            wifi: None,
            wired: false,
            poe_plus: true,
            ip: None,
            gateway: None,
            dns: None,
            wifi_password: None,
            accept_terms: terms == Some(true),
            decline_terms: terms != Some(true),
            display_pin: Some(device.pin.clone()),
            device_name,
            orientation: Some(if portrait {
                crate::OrientationArg::Portrait
            } else {
                crate::OrientationArg::Landscape
            }),
            sleep_time: Some(match sleep_time.minutes() {
                Some(m) => m.to_string(),
                None => "off".to_string(),
            }),
            network_standby: standby.map(|on| if on { "on" } else { "off" }.to_string()),
            daily_refresh: Some(format!("{:02}:{:02}", refresh.hour, refresh.minute)),
            list: false,
            probe: false,
            scan_time: 8,
            no_save: false,
            // What it shows stays: no identification image
            no_placeholder: true,
        };
        crate::provision::run(args).await
    }
    #[cfg(not(feature = "ble"))]
    {
        // Read for the setup, which needs Bluetooth
        let _ = (portrait, sleep_time, standby, refresh, device_name, terms);
        let name = device.name.as_deref().unwrap_or("<name>");
        println!(
            "   This emdx was built without Bluetooth: set it up from one that has it, \
             with `emdx setup {name} --poe-plus` and its display PIN as the pairing PIN."
        );
        Ok(())
    }
}

/// The ePaper app's "Sleep mode" setting. It isn't a display setting of its own:
/// the app derives it from the sleep time and network standby, and sets those two
/// (`PowerAndEnergySavingSetting.SleepModeSetting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SleepMode {
    /// Sleeps after the sleep time, network standby on: Wake-on-LAN wakes it
    Sleep,
    /// Sleeps after the sleep time, network standby off: only its power button wakes it
    DeepSleep,
    /// Never sleeps (sleep time off, network standby on)
    Off,
}

/// The app's message when sleep mode off is picked on battery
pub(crate) const SLEEP_MODE_OFF_NEEDS_POWER: &str = "To turn off sleep mode, connect the \
    device to a power cord. If not connected, it will enter sleep mode after 3 hours.";

/// Never sleeping (sleep mode off, sleep time off) is only for a display on mains
/// power, as in the app. A display that doesn't report its power source is let through.
pub(crate) async fn ensure_plugged_in(s: &mut Session) -> Result<()> {
    if s.battery().await.ok().and_then(|b| b.plugged_in()) == Some(false) {
        bail!("{SLEEP_MODE_OFF_NEEDS_POWER}");
    }
    Ok(())
}

/// Sleep time used when a sleep mode is picked while the display never sleeps:
/// 20 minutes, what "Reset Settings" sets on an EM32DX.
pub(crate) const DEFAULT_SLEEP_TIME: SleepTime = SleepTime::Minutes(20);

impl SleepMode {
    pub(crate) fn parse(v: &str) -> Result<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "sleep" | "on" => Ok(Self::Sleep),
            "deep-sleep" | "deep" => Ok(Self::DeepSleep),
            "off" => Ok(Self::Off),
            other => bail!("invalid sleep mode {other:?} (sleep, deep-sleep or off)"),
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::DeepSleep => "deep-sleep",
            Self::Off => "off",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Sleep => "sleep mode (Wake-on-LAN wakes it)",
            Self::DeepSleep => "deep sleep mode (only its power button wakes it)",
            Self::Off => "off (never sleeps)",
        }
    }

    /// The app's rule: a sleep time of "off" means always on, whatever the standby
    pub(crate) fn of(sleep_time: SleepTime, network_standby: bool) -> Self {
        match (sleep_time, network_standby) {
            (SleepTime::Off, _) => Self::Off,
            (_, true) => Self::Sleep,
            (_, false) => Self::DeepSleep,
        }
    }

    /// Set the two settings behind it. Picking a sleep mode on a display that never
    /// sleeps also sets [`DEFAULT_SLEEP_TIME`]; otherwise its sleep time is kept.
    /// Returns the sleep time it leaves.
    pub(crate) async fn apply(self, s: &mut Session) -> Result<SleepTime> {
        match self {
            Self::Off => {
                ensure_plugged_in(s).await?;
                s.set_sleep_time(SleepTime::Off).await?;
                s.set_network_standby(true).await?;
                Ok(SleepTime::Off)
            }
            Self::Sleep | Self::DeepSleep => {
                let mut sleep_time = s.sleep_time().await?;
                if sleep_time == SleepTime::Off {
                    sleep_time = DEFAULT_SLEEP_TIME;
                    s.set_sleep_time(sleep_time).await?;
                }
                s.set_network_standby(self == Self::Sleep).await?;
                Ok(sleep_time)
            }
        }
    }

    /// Read it back from the display
    pub(crate) async fn read(s: &mut Session) -> Result<Self> {
        let sleep_time = s.sleep_time().await?;
        let standby = s
            .network_standby()
            .await
            .context("the display didn't report its network standby state")?;
        Ok(Self::of(sleep_time, standby))
    }
}

pub(crate) async fn sleep_mode(device: &Target, value: Option<&str>) -> Result<()> {
    let wanted = value.map(SleepMode::parse).transpose()?;
    let mut s = connect(device).await?;
    // Set: say what the display acknowledged. Read right after the change, it can
    // still report the old value for a few seconds.
    let state = match wanted {
        Some(mode) => mode.apply(&mut s).await.map(|t| (mode, Some(t))),
        None => match SleepMode::read(&mut s).await {
            Ok(mode) => Ok((mode, s.sleep_time().await.ok())),
            Err(e) => Err(e),
        },
    };
    s.close().await;
    let (mode, sleep_time) = state?;
    println!(
        "{}Sleep mode: {}",
        if wanted.is_some() { "✅ " } else { "" },
        mode.label()
    );
    if mode != SleepMode::Off {
        if let Some(t) = sleep_time {
            println!("   Sleeps {t} after new content (`emdx sleep-time` changes it).");
        }
    }
    Ok(())
}

/// Save a PIN the display took (see [`change_pin_on_display`]). The display may
/// have been renamed or found at a new address meanwhile: it is looked up by name,
/// else by the address it was reached at, else by its MAC, and its address is
/// updated too. Never silent: when it can't be found, the error gives the new PIN.
pub(crate) fn save_changed_pin(
    cfg: &mut crate::config::CliConfig,
    device: &Target,
    reached: &str,
    new_pin: &str,
) -> Result<String> {
    let name = device
        .name
        .as_deref()
        .filter(|n| cfg.displays.contains_key(*n))
        .map(str::to_string)
        .or_else(|| {
            cfg.displays
                .iter()
                .find(|(_, d)| d.host == reached)
                .or_else(|| {
                    let mac = device.mac.as_deref()?;
                    cfg.displays.iter().find(|(_, d)| {
                        d.mac
                            .as_deref()
                            .is_some_and(|m| m.eq_ignore_ascii_case(mac))
                    })
                })
                .map(|(n, _)| n.clone())
        });
    let Some(name) = name else {
        bail!(
            "the display took the new PIN {new_pin}, but it is no longer among the saved \
             displays: add it again with that PIN"
        );
    };
    let entry = cfg.displays.get_mut(&name).expect("just found");
    entry.pin = new_pin.to_string();
    entry.host = reached.to_string();
    Ok(name)
}

/// A display PIN: exactly 6 digits (the app: "Your PIN must contain at least 6 numbers",
/// and the display's PIN command takes 6)
pub(crate) fn check_new_pin(pin: &str) -> Result<()> {
    crate::config::validate_pin(pin)
}

/// Change the display PIN like the app's "Change PIN" (`MDCPinCommand.Set`,
/// `1B 87` + the digits), then log in with the new PIN to make sure the display
/// took it. Connecting with the current PIN already proves it is right, which is
/// what the app asks for first. The caller saves the new PIN on success.
/// Change the PIN on the display and check it took. Returns the address the display
/// was reached at (it may have moved), to save the new PIN with: see
/// [`save_changed_pin`].
pub(crate) async fn change_pin_on_display(device: &Target, new_pin: &str) -> Result<String> {
    check_new_pin(new_pin)?;
    if new_pin == device.pin {
        bail!("that is already the display PIN");
    }
    let (mut s, host) = connect_at(device).await?;
    let sent = s.set_pin(new_pin).await;
    s.close().await;
    sent.context("the display refused the new PIN")?;

    emdx_controller::say!("🔑 Checking that the display takes the new PIN...");
    // Where it was reached, which is where it took the new PIN
    let with_new = Device::new(&host, new_pin);
    let mut last = None;
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        match with_new.connect(DEFAULT_CONNECT_TIMEOUT).await {
            Ok(s) => {
                s.close().await;
                return Ok(host);
            }
            // A refused PIN counts towards the display's lockout ("Blocked" after
            // about 5 wrong PINs): never retry that, only connection errors
            Err(e @ mdc::MdcError::AuthFailed(_)) => {
                last = Some(e);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    // Not with the new one: say whether the old one still works
    let old = Device::new(&host, &device.pin)
        .connect(DEFAULT_CONNECT_TIMEOUT)
        .await;
    let why = last.map(|e| e.to_string()).unwrap_or_default();
    match old {
        Ok(s) => {
            s.close().await;
            bail!("the display didn't take the new PIN ({why}); its PIN is still the old one")
        }
        Err(_) => bail!(
            "couldn't log in with the new PIN ({why}) nor the old one: try both later \
             (`emdx displays` keeps the old one for now)"
        ),
    }
}

/// The app's "Empty storage": the stored images and content. (The certificate kinds
/// of the same command are refused by the display, and the app never sends them.)
pub(crate) async fn empty_storage(device: &Target, yes: bool) -> Result<()> {
    let what = "all images and content stored on";
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("pass --yes to erase {what} the display");
        }
        println!("The screen then shows its stock wallpaper; the next image sent replaces it.");
        if !confirm(
            &mut Terminal,
            &format!("Erase {what} {}?", label(device)),
            false,
        )? {
            println!("Nothing erased.");
            return Ok(());
        }
    }
    let mut s = connect(device).await?;
    let erased = s.empty_storage(StorageKind::Files).await;
    s.close().await;
    erased?;
    println!("✅ Erased");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{wait_for_notice, NoticeTiming, ScreenCheck, RESET_NOTICE_NAME};
    use crate::config::Target;
    use std::time::Duration;

    /// Answers from lists: what the display "shows" at each request, and the
    /// thumbnails it then sends on its own
    struct Scripted(Vec<anyhow::Result<Option<String>>>, Vec<Option<String>>);

    impl ScreenCheck for Scripted {
        async fn showing(&mut self, _: &Target) -> anyhow::Result<Option<String>> {
            if self.0.is_empty() {
                return Ok(Some("emdx image".into()));
            }
            self.0.remove(0)
        }

        async fn next_drawn(
            &mut self,
            _: &Target,
            wait: Duration,
        ) -> anyhow::Result<Option<String>> {
            if self.1.is_empty() {
                tokio::time::sleep(wait).await;
                return Ok(None);
            }
            Ok(self.1.remove(0))
        }
    }

    fn quick() -> NoticeTiming {
        NoticeTiming {
            timeout: Duration::from_millis(200),
            drawn: Duration::from_millis(100),
            settle: Duration::ZERO,
            unconfirmed: Duration::ZERO,
            every: Duration::from_millis(1),
        }
    }

    fn target() -> Target {
        Target {
            name: Some("lobby".into()),
            host: "192.0.2.1".into(),
            pin: "123456".into(),
            mac: None,
        }
    }

    #[tokio::test]
    async fn the_reset_waits_until_the_notice_is_drawn() {
        // The old image, an upload that didn't come, then switched to the notice
        let mut check = Scripted(
            vec![
                Ok(Some("emdx image".into())),
                Err(anyhow::anyhow!("no thumbnail arrived")),
                Ok(Some(RESET_NOTICE_NAME.into())),
            ],
            // Then its own thumbnails: an older one, then the notice once drawn
            vec![Some("emdx image".into()), Some(RESET_NOTICE_NAME.into())],
        );
        let started = std::time::Instant::now();
        wait_for_notice(&target(), &mut check, quick())
            .await
            .unwrap();
        assert!(check.0.is_empty(), "asked until it switched to the notice");
        assert!(check.1.is_empty(), "then waited until it was drawn");
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "not waited out"
        );
    }

    #[tokio::test]
    async fn without_word_from_the_display_the_drawing_time_is_waited_out() {
        let mut check = Scripted(vec![Ok(Some(RESET_NOTICE_NAME.into()))], vec![]);
        let started = std::time::Instant::now();
        wait_for_notice(&target(), &mut check, quick())
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test]
    async fn no_reset_when_the_notice_never_shows() {
        let mut check = Scripted(vec![], vec![]);
        let err = wait_for_notice(&target(), &mut check, quick())
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("was not reset") && msg.contains("emdx image"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn a_display_without_thumbnails_gets_the_redraw_time() {
        let nak = emdx_controller::mdc::MdcError::Nak {
            command: 0xC7,
            payload: vec![],
        };
        let mut check = Scripted(vec![Err(anyhow::Error::new(nak))], vec![]);
        wait_for_notice(&target(), &mut check, quick())
            .await
            .unwrap();
    }

    use super::*;

    #[test]
    fn a_changed_pin_is_saved_even_if_renamed_or_moved_meanwhile() {
        use crate::config::{CliConfig, DisplayEntry};
        let entry = |host: &str, mac: &str| DisplayEntry {
            host: host.into(),
            pin: "111111".into(),
            mac: Some(mac.into()),
            bluetooth: None,
        };
        let device = Target {
            name: Some("lobby".into()),
            host: "192.0.2.10".into(),
            pin: "111111".into(),
            mac: Some("AA:BB:CC:DD:EE:01".into()),
        };

        // Renamed in another tab meanwhile: found by the address it was reached at
        let mut cfg = CliConfig::default();
        cfg.upsert("hall", entry("192.0.2.10", "AA:BB:CC:DD:EE:01"), true)
            .unwrap();
        cfg.upsert("other", entry("192.0.2.20", "AA:BB:CC:DD:EE:02"), false)
            .unwrap();
        assert_eq!(
            save_changed_pin(&mut cfg, &device, "192.0.2.10", "222222").unwrap(),
            "hall"
        );
        assert_eq!(cfg.displays["hall"].pin, "222222");
        assert_eq!(cfg.displays["other"].pin, "111111", "only that one");

        // Renamed and reached at a new address: found by its MAC, address updated
        let mut cfg = CliConfig::default();
        cfg.upsert("hall", entry("192.0.2.10", "aa:bb:cc:dd:ee:01"), true)
            .unwrap();
        save_changed_pin(&mut cfg, &device, "192.0.2.99", "222222").unwrap();
        assert_eq!(cfg.displays["hall"].pin, "222222");
        assert_eq!(cfg.displays["hall"].host, "192.0.2.99");

        // Gone: an error that says which PIN it now has
        let mut cfg = CliConfig::default();
        cfg.upsert("other", entry("192.0.2.20", "AA:BB:CC:DD:EE:02"), true)
            .unwrap();
        let err = save_changed_pin(&mut cfg, &device, "192.0.2.10", "222222").unwrap_err();
        assert!(err.to_string().contains("222222"), "{err}");
    }

    #[test]
    fn sleep_time_values() {
        assert_eq!(parse_sleep_time("off").unwrap(), SleepTime::Off);
        assert_eq!(parse_sleep_time("20").unwrap(), SleepTime::Minutes(20));
        assert_eq!(parse_sleep_time("60min").unwrap(), SleepTime::Minutes(60));
        // Custom times, in minutes, from 5 min to 23:59
        assert_eq!(parse_sleep_time("15").unwrap(), SleepTime::Custom(15));
        assert_eq!(parse_sleep_time("1:30").unwrap(), SleepTime::Custom(90));
        assert_eq!(parse_sleep_time("2h").unwrap(), SleepTime::Custom(120));
        assert_eq!(parse_sleep_time("23h59").unwrap(), SleepTime::Custom(1439));
        assert!(parse_sleep_time("4").is_err());
        assert!(parse_sleep_time("24:00").is_err());
        assert!(parse_sleep_time("1:75").is_err());
        assert!(parse_sleep_time("soon").is_err());
        // Hours that overflow 16 bits (1093 × 60 = 65580) are refused, not wrapped
        // into 44 minutes
        assert!(parse_sleep_time("1093:00").is_err());
        assert!(parse_sleep_time("65535h").is_err());
    }

    #[test]
    fn refresh_values() {
        assert_eq!(parse_refresh("23:00").unwrap(), Some((23, 0)));
        assert_eq!(parse_refresh("now").unwrap(), None);
        assert!(parse_refresh("24:00").is_err());
        assert!(parse_refresh("7h").is_err());
    }
}

#[cfg(test)]
mod sleep_mode_tests {
    use super::*;

    #[test]
    fn derived_like_the_app() {
        assert_eq!(SleepMode::of(SleepTime::Off, true), SleepMode::Off);
        assert_eq!(SleepMode::of(SleepTime::Off, false), SleepMode::Off);
        assert_eq!(
            SleepMode::of(SleepTime::Minutes(20), true),
            SleepMode::Sleep
        );
        assert_eq!(
            SleepMode::of(SleepTime::Minutes(5), false),
            SleepMode::DeepSleep
        );
    }

    #[test]
    fn keys_round_trip() {
        for m in [SleepMode::Sleep, SleepMode::DeepSleep, SleepMode::Off] {
            assert_eq!(SleepMode::parse(m.key()).unwrap(), m);
        }
        assert!(SleepMode::parse("hibernate").is_err());
    }
}
