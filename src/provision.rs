//! First-time setup ("OOBE") of a display, following the Samsung ePaper app:
//!
//! 1. Bluetooth: wait 2 s, authorize with the PIN, probe PoE/EAP support,
//!    send the network settings, wait for an address.
//! 2. MDC over the network: set the clock, offer the terms, change the PIN
//!    (optional), select the mobile content player (MobileCMS, needed to show
//!    images sent over MDC), mark setup as complete, then name the display.

use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::{
    ble::{
        proto::{AuthResult, NetworkAddress, StaticIp},
        session::{configure_network, wait_for_address, BleSession, Link, NetworkPlan},
    },
    mdc::{self, Device},
};

/// What to apply to the display.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The pairing PIN: the 6 digits shown under the QR code on the setup screen.
    pub pin: String,
    pub network: NetworkPlan,
    /// A fixed address; `None`: automatic (DHCP)
    pub address: Option<StaticIp>,
    pub device_name: Option<String>,
    pub new_pin: Option<String>,
    /// Settings asked at the end of the app's setup (the app's defaults unless chosen)
    pub settings: SetupSettings,
}

/// The settings pages at the end of the ePaper app's setup, applied before
/// setup is marked complete (in the app's order). Always all four: a display's
/// current values can't be read before it is set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupSettings {
    /// `true` for portrait, `false` for landscape
    pub portrait: bool,
    pub sleep_time: mdc::SleepTime,
    pub network_standby: bool,
    /// Daily refresh (screen protection) at `(hour, minute)`
    pub daily_refresh: (u8, u8),
}

impl Default for SetupSettings {
    /// What the ePaper app's setup pages start from (`DeviceSetting.Companion.a()`):
    /// portrait, sleep after 20 minutes, network standby off, screen protection at
    /// 01:00 (also what an EM32DX has after "Reset All").
    fn default() -> Self {
        SetupSettings {
            portrait: true,
            sleep_time: mdc::SleepTime::Minutes(20),
            network_standby: false,
            daily_refresh: (1, 0),
        }
    }
}

/// Timings (shortened in tests).
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Pause before authorizing (the app waits 2 s)
    pub auth_pause: Duration,
    /// Pause after setting PoE (the app waits 3 s)
    pub poe_pause: Duration,
    pub address_timeout: Duration,
    pub address_poll: Duration,
    /// How long to keep retrying the first MDC connection
    pub mdc_connect_window: Duration,
    pub mdc_retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            auth_pause: Duration::from_secs(2),
            poe_pause: Duration::from_secs(3),
            address_timeout: Duration::from_secs(90),
            address_poll: Duration::from_secs(3),
            mdc_connect_window: Duration::from_secs(60),
            // The app retries the MDC connection every 2 s
            mdc_retry: Duration::from_secs(2),
        }
    }
}

/// Bluetooth phase: authorize, configure the network, wait for an address.
pub async fn network_phase<L: Link>(
    ble: &mut BleSession<L>,
    plan: &Plan,
    timing: Timing,
    progress: &mut dyn FnMut(&str),
) -> Result<NetworkAddress> {
    // Everything checkable is checked before the display is changed at all
    if let Some(name) = &plan.device_name {
        mdc::check_device_name(name)?;
    }
    if let Some(pin) = &plan.new_pin {
        if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            bail!("the new display PIN must be 6 digits");
        }
    }
    progress("🔐 Authorizing with the display's PIN...");
    tokio::time::sleep(timing.auth_pause).await;
    match ble
        .authorize(&plan.pin)
        .await
        .context("Bluetooth authorization")?
    {
        r if r.is_ok() => {}
        AuthResult::WrongPin => {
            bail!("wrong PIN — use the pairing PIN: the 6 digits under the QR code on the display")
        }
        other => bail!("Bluetooth authorization failed: {other}"),
    }
    // The app's capability probes, in its order. It only offers PoE+ when the
    // display says it has it.
    let poe = ble.poe_available().await;
    let _eap = ble.eap_supported().await.unwrap_or(false);
    if matches!(plan.network, NetworkPlan::Wired { poe: true }) {
        match poe {
            Ok(true) => {}
            // Only the display's explicit "not supported" stops the setup here
            Ok(false) => bail!(
                "this display has no PoE+ (it answered \"not supported\" over Bluetooth); choose the wired network without PoE+, or Wi-Fi"
            ),
            // Anything else: carry on; the display refuses the wired network itself
            // if PoE+ can't work
            Err(e) => progress(&format!(
                "⚠️  Couldn't check PoE+ support ({e:#}); trying anyway"
            )),
        }
    }
    progress(match plan.network {
        NetworkPlan::Wifi { .. } => "📶 Sending Wi-Fi settings...",
        NetworkPlan::Wired { poe: true } => "🔌 Selecting the wired network with PoE+...",
        NetworkPlan::Wired { poe: false } => "🔌 Selecting the wired network...",
    });
    if let Some(ip) = &plan.address {
        progress(&format!("🔢 Fixed address: {ip}"));
    }
    configure_network(ble, &plan.network, plan.address.as_ref(), timing.poe_pause).await?;
    progress("⏳ Waiting for the display to join the network...");
    let waiting = crate::log::wait_spinner(Some(timing.address_timeout));
    let addr = wait_for_address(ble, timing.address_timeout, timing.address_poll).await;
    drop(waiting);
    let addr = addr
        .map_err(|e| anyhow::anyhow!("{e:#} ({})", plan.network.hint()))?;
    if let Some(ip) = &plan.address {
        if addr.ip != ip.ip {
            bail!(
                "the display reports the address {} instead of the fixed address {} it was given",
                addr.ip,
                ip.ip
            );
        }
    }
    Ok(addr)
}

/// How long one MDC command may take during setup (the app's read timeout)
const SETUP_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// How many times one setup step is sent again after the display dropped the session
const STEP_RETRIES: u32 = 3;

/// The display went away mid-command (restarting its network or turning its screen),
/// as opposed to answering with an error: worth reconnecting
fn dropped(e: &mdc::MdcError) -> bool {
    matches!(
        e,
        mdc::MdcError::Timeout(_) | mdc::MdcError::Closed | mdc::MdcError::Io(_) | mdc::MdcError::Tls(_)
    )
}

/// Connect, retrying for `timing.mdc_connect_window` (the display may still be
/// starting its network, or restarting a part of itself). A refused PIN is final;
/// `gave_up` says what it means when the display never answers.
async fn connect_with_retries(
    device: &Device,
    timing: Timing,
    gave_up: &str,
) -> Result<mdc::Session> {
    let deadline = tokio::time::Instant::now() + timing.mdc_connect_window;
    loop {
        match device.connect(mdc::DEFAULT_CONNECT_TIMEOUT).await {
            Ok(s) => return Ok(s),
            Err(mdc::MdcError::AuthFailed(why)) => bail!("MDC login failed: {why}"),
            Err(e) if tokio::time::Instant::now() >= deadline => {
                return Err(anyhow::Error::new(e).context(gave_up.to_string()))
            }
            Err(_) => tokio::time::sleep(timing.mdc_retry).await,
        }
    }
}

/// Outcome of the MDC phase.
#[derive(Debug, Clone, Default)]
pub struct Finished {
    pub terms_url: Option<String>,
    /// `Some(false)` when the display has terms that were not accepted.
    pub terms_accepted: Option<bool>,
    /// The MAC address of the network in use (Wi-Fi, or the wired dongle), for
    /// Wake-on-LAN
    pub mac: Option<String>,
    /// PIN to use from now on.
    pub pin: String,
}

/// MDC phase on the freshly connected display.
///
/// `accept_terms` is called with the terms page URL when the display has
/// terms that weren't accepted yet; it must only return `true` when the user
/// agreed. Declining sends nothing and setup continues, as in the app.
pub async fn finish_phase(
    host: &str,
    port: u16,
    plan: &Plan,
    timing: Timing,
    progress: &mut dyn FnMut(&str),
    accept_terms: &mut dyn FnMut(&str) -> Result<bool>,
) -> Result<Finished> {
    progress(&format!("🔗 Connecting to {host} over the network..."));
    // The app waits up to 20 s for each answer; a display turning its screen to a new
    // orientation takes longer than emdx's usual 8 s
    let device_for = |pin: &str| {
        Device::new(host, pin)
            .with_port(port)
            .with_command_timeout(SETUP_COMMAND_TIMEOUT)
    };
    let mut device = device_for(&plan.pin);
    let mut s = connect_with_retries(
        &device,
        timing,
        &format!("the display joined the network but MDC on {host}:{port} did not answer"),
    )
    .await?;

    let result: Result<Finished> = async {
        // A display that just joined the network sometimes drops the session (it
        // restarts a part of itself, or turns its screen): reconnect and send the
        // step again. Every step here sets a value, so sending it twice is harmless.
        macro_rules! step {
            ($what:expr, $call:expr) => {{
                let mut retries = 0;
                loop {
                    match $call.await {
                        Ok(v) => break v,
                        Err(e) if dropped(&e) && retries < STEP_RETRIES => {
                            retries += 1;
                            progress(&format!(
                                "⏳ The display dropped the connection ({e}); reconnecting..."
                            ));
                            s = connect_with_retries(
                                &device,
                                timing,
                                concat!("the display stopped answering while ", $what),
                            )
                            .await?;
                        }
                        Err(e) => return Err(anyhow::Error::new(e).context($what)),
                    }
                }
            }};
        }

        progress("🕒 Setting the clock...");
        step!(
            "setting the clock",
            s.set_clock(&chrono::Local::now().naive_local())
        );

        let terms = match s.terms().await {
            Ok(terms) => terms,
            Err(e) => {
                progress(&format!(
                    "⚠️  Couldn't read the terms & conditions ({e}); carrying on without them"
                ));
                // Its answer may still come, in the large frame format, and be read
                // as the answer to the next command: a fresh session can't mix them up.
                // A dropped session needs one anyway.
                if dropped(&e) {
                    // (replacing it drops the old one, which closes its socket)
                    s = connect_with_retries(
                        &device,
                        timing,
                        "the display stopped answering after the terms & conditions",
                    )
                    .await?;
                }
                Default::default()
            }
        };
        let mut terms_accepted = terms.agreed;
        if let (false, Some(url)) = (terms.agreed == Some(true), terms.url.as_deref()) {
            if accept_terms(url)? {
                progress("📄 Accepting the terms & conditions...");
                step!("accepting the terms", s.accept_terms());
                terms_accepted = Some(true);
            } else {
                progress("⚠️  Terms & conditions not accepted (nothing was sent)");
                terms_accepted = Some(false);
            }
        }

        // The app's settings pages: orientation, sleep time and network standby,
        // daily refresh, then the PIN
        let set = plan.settings;
        progress(if set.portrait {
            "🔄 Orientation: portrait..."
        } else {
            "🔄 Orientation: landscape..."
        });
        match s.set_portrait(set.portrait).await {
            Ok(()) => {}
            // Turning the screen can leave it silent for a while, or drop the
            // session: reconnect, check it took, carry on
            Err(e) if dropped(&e) => {
                progress("⏳ The display is turning its screen; waiting for it to answer again...");
                s = connect_with_retries(
                    &device,
                    timing,
                    "the display didn't answer again after changing its orientation",
                )
                .await?;
                if step!("checking the orientation", s.portrait()) != set.portrait {
                    step!("setting the orientation", s.set_portrait(set.portrait));
                }
            }
            Err(e) => return Err(anyhow::Error::new(e).context("setting the orientation")),
        }
        // Never sleeping needs mains power (the app's rule): on battery, the default
        // sleep time instead of failing the setup here
        let mut sleep_time = set.sleep_time;
        if sleep_time == mdc::SleepTime::Off
            && s.battery().await.ok().and_then(|b| b.plugged_in()) == Some(false)
        {
            sleep_time = SetupSettings::default().sleep_time;
            progress(&format!(
                "⚠️  Sleep after: {sleep_time}, not never. To turn off sleep mode, connect the \
                 device to a power cord."
            ));
        } else {
            progress(&format!("💤 Sleep after: {sleep_time}..."));
        }
        step!("setting the sleep time", s.set_sleep_time(sleep_time));
        progress(if set.network_standby {
            "📶 Network standby: on..."
        } else {
            "📶 Network standby: off..."
        });
        step!(
            "setting network standby",
            s.set_network_standby(set.network_standby)
        );
        let (h, m) = set.daily_refresh;
        progress(&format!("🔁 Screen protection time: {h:02}:{m:02}..."));
        step!(
            "setting the screen protection time",
            s.set_daily_refresh(Some((h, m)))
        );
        let mut pin = plan.pin.clone();
        if let Some(new_pin) = &plan.new_pin {
            progress("🔑 Changing the PIN...");
            match s.set_pin(new_pin).await {
                Ok(()) => {}
                // Dropped before its answer: the change may or may not have
                // happened. The old PIN tells: still accepted, send it again;
                // refused, it took.
                Err(e) if dropped(&e) => {
                    progress(&format!(
                        "⏳ The display dropped the connection ({e}); reconnecting..."
                    ));
                    match connect_with_retries(
                        &device,
                        timing,
                        "the display stopped answering while changing the PIN",
                    )
                    .await
                    {
                        Ok(again) => {
                            s = again;
                            s.set_pin(new_pin).await.context("changing the PIN")?;
                        }
                        Err(e) if format!("{e:#}").contains("MDC login failed") => {
                            s = connect_with_retries(
                                &device_for(new_pin),
                                timing,
                                "the display stopped answering after changing the PIN",
                            )
                            .await?;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(anyhow::Error::new(e).context("changing the PIN")),
            }
            pin = new_pin.clone();
            // Reconnections from now on log in with it
            device = device_for(new_pin);
        }
        let rest: Result<()> = async {
            // The app's last setting before completing setup. Without it the display
            // downloads images sent over MDC but doesn't show them.
            progress("🖼  Selecting the mobile content player...");
            step!(
                "selecting the content player",
                s.set_content_player(mdc::content_player::MOBILE_CMS)
            );
            progress("✅ Marking setup as complete...");
            step!("completing setup", s.set_setup_done(true));
            // Device name is the app's last step
            if let Some(name) = &plan.device_name {
                progress(&format!("🏷  Naming the display \"{name}\"..."));
                step!("setting the device name", s.set_device_name(name));
            }
            Ok(())
        }
        .await;
        // Past the PIN change, a failure must still say which PIN it now asks
        if let Err(e) = rest {
            return Err(match &plan.new_pin {
                Some(new_pin) => e.context(format!(
                    "the display PIN is now {new_pin} (it was changed before this failed)"
                )),
                None => e,
            });
        }
        let mac = match plan.network {
            NetworkPlan::Wifi { .. } => s.wifi_mac().await.ok(),
            NetworkPlan::Wired { .. } => s.wired_mac().await.ok(),
        };
        Ok(Finished {
            terms_url: terms.url,
            terms_accepted,
            mac,
            pin,
        })
    }
    .await;
    s.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble::session::fake::FakeDisplay;

    fn fast() -> Timing {
        Timing {
            auth_pause: Duration::ZERO,
            poe_pause: Duration::ZERO,
            address_timeout: Duration::from_millis(200),
            address_poll: Duration::from_millis(1),
            mdc_connect_window: Duration::from_millis(200),
            mdc_retry: Duration::from_millis(20),
        }
    }

    fn plan(pin: &str) -> Plan {
        Plan {
            pin: pin.into(),
            network: NetworkPlan::Wifi {
                ssid: "Home".into(),
                password: "secret".into(),
            },
            address: None,
            device_name: None,
            new_pin: None,
            settings: Default::default(),
        }
    }

    #[tokio::test]
    async fn network_phase_returns_the_address() {
        let mut ble = BleSession::new(FakeDisplay::new("123456"));
        let mut log = Vec::new();
        let addr = network_phase(&mut ble, &plan("123456"), fast(), &mut |m| {
            log.push(m.to_string())
        })
        .await
        .unwrap();
        assert_eq!(addr.ip.to_string(), "192.168.1.77");
        assert!(log[0].contains("Authorizing") && log.iter().any(|l| l.contains("Wi-Fi")));
        assert_eq!(ble.into_link().wifi, Some(("Home".into(), "secret".into())));
    }

    #[tokio::test]
    async fn poe_plus_on_a_display_without_it_changes_nothing() {
        let mut ble = BleSession::new(FakeDisplay::new("123456"));
        let mut p = plan("123456");
        p.network = NetworkPlan::Wired { poe: true };
        let err = network_phase(&mut ble, &p, fast(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no PoE+"), "{err}");
        let d = ble.into_link();
        assert!(d.network_type.is_none() && d.ip_config.is_none());
    }

    #[tokio::test]
    async fn poe_plus_setup_joins_the_wired_network() {
        let mut d = FakeDisplay::new("123456");
        d.poe_supported = true;
        let mut ble = BleSession::new(d);
        let mut p = plan("123456");
        p.network = NetworkPlan::Wired { poe: true };
        let mut log = Vec::new();
        let addr = network_phase(&mut ble, &p, fast(), &mut |m| log.push(m.to_string()))
            .await
            .unwrap();
        assert_eq!(addr.ip.to_string(), "192.168.1.77");
        assert!(log.iter().any(|l| l.contains("PoE+")), "{log:?}");
        assert_eq!(ble.into_link().network_type, Some(0));
    }

    #[tokio::test]
    async fn a_fixed_address_is_sent_and_confirmed() {
        let mut ble = BleSession::new(FakeDisplay::new("123456"));
        let mut p = plan("123456");
        p.address =
            Some(StaticIp::parse("10.1.2.3/16", None, "10.1.0.1", Some("1.1.1.1")).unwrap());
        let mut log = Vec::new();
        let addr = network_phase(&mut ble, &p, fast(), &mut |m| log.push(m.to_string()))
            .await
            .unwrap();
        assert_eq!(addr.ip.to_string(), "10.1.2.3");
        assert!(
            log.iter().any(|l| l.contains("Fixed address: 10.1.2.3/16")),
            "{log:?}"
        );
        let d = ble.into_link();
        assert_eq!(d.wifi, Some(("Home".into(), "secret".into())));
        assert_eq!(
            d.ip_config.as_deref().map(|c| c[0]),
            Some(16),
            "static, /16"
        );
    }

    #[tokio::test]
    async fn a_name_the_display_cant_take_stops_before_anything_is_sent() {
        let mut ble = BleSession::new(FakeDisplay::new("123456"));
        let mut p = plan("123456");
        p.device_name = Some("x".repeat(70));
        let err = network_phase(&mut ble, &p, fast(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("1-64 bytes"), "{err}");
        assert!(
            ble.into_link().received.is_empty(),
            "nothing sent to the display"
        );
    }

    #[tokio::test]
    async fn wrong_pin_stops_before_any_change() {
        let mut ble = BleSession::new(FakeDisplay::new("123456"));
        let err = network_phase(&mut ble, &plan("000000"), fast(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("wrong PIN"), "{err}");
        let d = ble.into_link();
        assert!(d.wifi.is_none() && d.ip_config.is_none());
    }
}
