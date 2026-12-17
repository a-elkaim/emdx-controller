//! `emdx setup`: first-time setup of a display over Bluetooth, then MDC.

use std::{io::IsTerminal, time::Duration};

use anyhow::{bail, Context, Result};
use clap::Args;

use emdx_controller::{
    ble::{
        platform::{self as bluetooth, DisplayLink},
        Found,
        proto::{self, StaticIp},
        session::{BleSession, NetworkPlan},
    },
    discovery, mdc,
    provision::{self, Plan, Timing},
};

use crate::{
    config::{self, DisplayEntry, Target},
    setup::{ask_name, ask_required, confirm, Console, Terminal},
};

#[derive(Args, Debug)]
pub(crate) struct ProvisionArgs {
    /// Name to save the display under (prompted, or derived from its own name)
    pub name: Option<String>,
    /// Bluetooth address of the display (default: scan)
    #[arg(long)]
    pub address: Option<String>,
    /// The pairing PIN: the 6 digits under the QR code (or, for a display set up before, its display PIN)
    #[arg(long)]
    pub pairing_pin: Option<String>,
    /// Wi-Fi network name (2.4 GHz); the address is assigned automatically (DHCP)
    #[arg(long, conflicts_with_all = ["wired", "poe_plus"])]
    pub wifi: Option<String>,
    /// Use the wired network instead of Wi-Fi: an Ethernet dongle on the display's
    /// data USB port (address assigned automatically, DHCP)
    #[arg(long, conflicts_with = "poe_plus")]
    pub wired: bool,
    /// Use the wired network with PoE+: power and data over one Ethernet cable,
    /// through a PoE+ dongle on the display's power USB port (address assigned
    /// automatically, DHCP)
    #[arg(long, alias = "poe")]
    pub poe_plus: bool,
    /// A fixed IP address instead of an automatic one (DHCP), with its subnet mask:
    /// `192.168.1.50/24` or `192.168.1.50/255.255.255.0`. For every network type.
    #[arg(long, requires = "gateway")]
    pub ip: Option<String>,
    /// The gateway (router) for `--ip`
    #[arg(long, requires = "ip")]
    pub gateway: Option<String>,
    /// The DNS server for `--ip` (default: the gateway)
    #[arg(long, requires = "ip")]
    pub dns: Option<String>,
    /// Wi-Fi password (omit for an open network)
    #[arg(long, requires = "wifi")]
    pub wifi_password: Option<String>,
    /// Accept the display's terms & conditions (read them first; the URL is printed)
    #[arg(long, conflicts_with = "decline_terms")]
    pub accept_terms: bool,
    /// Decline the terms & conditions without asking (images work without them)
    #[arg(long)]
    pub decline_terms: bool,
    /// Display PIN to use from now on: 6 digits, required (asked twice, hidden, when
    /// omitted in a terminal). The pairing PIN is only for the setup.
    #[arg(long)]
    pub display_pin: Option<String>,
    /// Name set on the display itself (default: the name it is saved under in emdx)
    #[arg(long)]
    pub device_name: Option<String>,
    /// How the panel is mounted (default: asked, else portrait, the ePaper app's default)
    #[arg(long, value_enum)]
    pub orientation: Option<crate::OrientationArg>,
    /// Sleep after new content: off, minutes (45) or 1:30, from 5 minutes to 23:59 (default: asked, else 20 minutes)
    #[arg(long)]
    pub sleep_time: Option<String>,
    /// Stay reachable while asleep: on or off (default: asked, else off, the ePaper app's default)
    #[arg(long)]
    pub network_standby: Option<String>,
    /// Screen protection time: refresh the screen at HH:MM (default: asked, else 01:00)
    #[arg(long)]
    pub daily_refresh: Option<String>,
    /// Only list displays seen over Bluetooth
    #[arg(long)]
    pub list: bool,
    /// Developer check: connect, authorize, read status/address/Wi-Fi name; change nothing
    #[arg(long, hide = true, conflicts_with_all = ["list", "wifi", "wired", "poe_plus", "ip", "accept_terms", "decline_terms", "display_pin", "device_name", "orientation", "sleep_time", "network_standby", "daily_refresh"])]
    pub probe: bool,
    /// Bluetooth scan duration in seconds
    #[arg(long, default_value_t = 8)]
    pub scan_time: u64,
    /// Don't save the display to the emdx settings
    #[arg(long)]
    pub no_save: bool,
    /// Don't show the identification image (name and details) after setup
    #[arg(long)]
    pub no_placeholder: bool,
}

/// The display's Wi-Fi network: picked from a scan around this computer (2.4 GHz
/// only, strongest first) with the arrow keys, "Other network…" last for one not in
/// the list (a hidden network, say); typed when the scan isn't possible (on Linux it
/// needs root or CAP_NET_ADMIN) or finds nothing. Without a terminal to pick in, the
/// list is numbered: Enter takes the first, a number picks one, anything else is
/// taken as the name itself.
pub(crate) fn ask_ssid(
    con: &mut impl Console,
    scanned: Result<Vec<crate::wifi::WifiNetwork>>,
) -> Result<String> {
    let networks = match scanned {
        Ok(n) if !n.is_empty() => n,
        Ok(_) => {
            con.say("   No 2.4 GHz Wi-Fi network found around this computer: type its name.");
            return ask_required(con, "Wi-Fi network name (2.4 GHz)", None);
        }
        Err(e) => {
            con.say(&format!("   No Wi-Fi list ({e:#}): type its name."));
            return ask_required(con, "Wi-Fi network name (2.4 GHz)", None);
        }
    };
    // One line per network: name, signal and security, in columns. Names are shown
    // with their control characters made harmless (a network can be named anything);
    // the real name is what the display is given.
    let shown: Vec<String> = networks.iter().map(|n| crate::picker::printable(&n.ssid)).collect();
    let width = shown.iter().map(|s| s.chars().count()).max().unwrap_or(0);
    let lines: Vec<String> = networks
        .iter()
        .zip(&shown)
        .map(|(n, name)| {
            format!(
                "{name:<width$}  {:<9}{}",
                signal_bars(n.signal),
                match (n.security.as_str(), n.enterprise) {
                    (_, true) => "  WPA Enterprise (not supported by the display's setup)".to_string(),
                    ("", false) => "  open".to_string(),
                    (s, false) => format!("  {s}"),
                }
            )
        })
        .collect();
    // The display's setup takes a password only: WPA Enterprise networks are shown,
    // but can't be picked
    let refuse = |con: &mut dyn FnMut(&str), n: &crate::wifi::WifiNetwork| {
        con(&format!(
            "   {} uses WPA Enterprise, which the display's setup doesn't support: pick another.",
            crate::picker::printable(&n.ssid)
        ));
    };
    let first = networks.iter().position(|n| !n.enterprise);
    let mut items = lines.clone();
    items.push("Other network… (type its name)".to_string());
    let mut start = first.unwrap_or(networks.len());
    loop {
        match con.pick(
            "Wi-Fi network (2.4 GHz, the only ones the display joins):",
            &items,
            start,
        )? {
            None => break,
            Some(i) => match networks.get(i) {
                Some(n) if n.enterprise => {
                    refuse(&mut |l| con.say(l), n);
                    start = i;
                }
                Some(n) => return Ok(n.ssid.clone()),
                None => return ask_required(con, "Wi-Fi network name (2.4 GHz)", None),
            },
        }
    }
    con.say("Wi-Fi networks around this computer (2.4 GHz, the only ones the display joins):");
    for (i, line) in lines.iter().enumerate() {
        con.say(&format!("  {:>2}. {line}", i + 1));
    }
    loop {
        let answer = match first {
            Some(f) => con.ask(&format!(
                "Wi-Fi network: its number, or type a name [{}: {}]: ",
                f + 1,
                shown[f]
            ))?,
            None => con.ask("Wi-Fi network: type its name: ")?,
        };
        let answer = answer.trim();
        if answer.is_empty() {
            match first {
                Some(f) => return Ok(networks[f].ssid.clone()),
                None => continue,
            }
        }
        match answer.parse::<usize>() {
            Ok(i) if (1..=networks.len()).contains(&i) => {
                let n = &networks[i - 1];
                if n.enterprise {
                    refuse(&mut |l| con.say(l), n);
                    continue;
                }
                return Ok(n.ssid.clone());
            }
            // A number that isn't one of them, or text: the name itself
            _ => return Ok(answer.to_string()),
        }
    }
}

/// Signal 0-100 as four bars and the percentage
fn signal_bars(signal: u8) -> String {
    let lit = match signal {
        75.. => 4,
        50.. => 3,
        25.. => 2,
        _ => 1,
    };
    format!("{}{} {signal}%", &"▂▄▆█"[..lit * 3], "·".repeat(4 - lit))
}

fn describe(f: &Found) -> String {
    let name = f.name.as_deref().unwrap_or("(no name)");
    let state = match f.advert {
        Some(a) if a.configured => "setup mode, set up before",
        Some(_) => "setup mode, new",
        None => "not in setup mode",
    };
    let rssi = f.rssi.map(|r| format!(", {r} dBm")).unwrap_or_default();
    format!("{name} — {} ({state}{rssi})", f.address)
}

async fn scan(seconds: u64) -> Result<Vec<Found>> {
    println!("🔍 Scanning Bluetooth for EMDX displays ({seconds}s)...");
    let _waiting = emdx_controller::log::wait_spinner(Some(Duration::from_secs(seconds)));
    bluetooth::scan(Duration::from_secs(seconds)).await
}

/// Answers to the settings questions; `None` keeps the display's own value.
struct SetupChoices {
    settings: provision::SetupSettings,
    new_pin: Option<String>,
}

/// Ask `question` until `parse` accepts the answer; Enter (empty) gives `None`.
/// `on_enter` says what Enter does, shown in brackets: `Question [unchanged]: `.
fn ask_optional<T>(
    con: &mut impl Console,
    question: &str,
    on_enter: &str,
    parse: impl Fn(&str) -> Result<T>,
) -> Result<Option<T>> {
    loop {
        let answer = con.ask(&format!("{question} [{on_enter}]: "))?;
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(None);
        }
        match parse(answer) {
            Ok(v) => return Ok(Some(v)),
            Err(e) => con.say(&format!("{e:#}")),
        }
    }
}

/// `true` for portrait
fn parse_orientation(v: &str) -> Result<bool> {
    use clap::ValueEnum;
    let o = crate::OrientationArg::from_str(v, true)
        .map_err(|_| anyhow::anyhow!("use landscape or portrait"))?;
    Ok(o.is_portrait())
}

fn parse_on_off(v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "on" | "y" | "yes" => Ok(true),
        "off" | "n" | "no" => Ok(false),
        _ => bail!("answer on or off"),
    }
}

/// Automatic (Enter) or a fixed address, its gateway and DNS server
fn ask_address(con: &mut impl Console) -> Result<Option<StaticIp>> {
    loop {
        let ip = con.ask(
            "IP address: automatic (DHCP), or a fixed one with its subnet mask, e.g. 192.168.1.50/24 [automatic]: ",
        )?;
        let ip = ip.trim();
        if ip.is_empty() || ip.eq_ignore_ascii_case("automatic") || ip.eq_ignore_ascii_case("dhcp")
        {
            return Ok(None);
        }
        let gateway = ask_required(con, "  Gateway (router)", None)?;
        let dns = con.ask(&format!("  DNS server [{}]: ", gateway.trim()))?;
        match StaticIp::parse(ip, None, &gateway, Some(dns.as_str())) {
            Ok(s) => return Ok(Some(s)),
            Err(e) => con.say(&format!("{e}. Please try again.")),
        }
    }
}

/// `None` for Wi-Fi, `Some(poe)` for the wired network
fn parse_network_kind(v: &str) -> Result<Option<bool>> {
    match v.to_ascii_lowercase().replace([' ', '-'], "").as_str() {
        "wifi" | "w" => Ok(None),
        "wired" | "ethernet" | "lan" => Ok(Some(false)),
        "poe+" | "poe" | "poeplus" | "p" => Ok(Some(true)),
        _ => bail!("answer wifi, wired or poe+"),
    }
}

fn parse_hh_mm(v: &str) -> Result<(u8, u8)> {
    crate::settings::parse_refresh(v)?.context("give a time as HH:MM")
}

fn parse_new_pin(v: &str) -> Result<String> {
    if !valid_pin(v) {
        bail!("the PIN is 6 digits");
    }
    Ok(v.to_string())
}

/// The settings the ePaper app asks at the end of its setup: from flags, else
/// asked (Enter takes the app's default, shown in brackets), else the app's default.
fn setup_choices(
    args: &ProvisionArgs,
    interactive: bool,
    con: &mut impl Console,
) -> Result<SetupChoices> {
    let from_flag = |v: Option<&str>, parse: &dyn Fn(&str) -> Result<_>| v.map(parse).transpose();
    let mut orientation = args.orientation.map(|o| o.is_portrait());
    let mut sleep_time = args
        .sleep_time
        .as_deref()
        .map(crate::settings::parse_sleep_time)
        .transpose()?;
    let mut standby = from_flag(args.network_standby.as_deref(), &parse_on_off)?;
    let mut refresh = args.daily_refresh.as_deref().map(parse_hh_mm).transpose()?;
    let mut new_pin = args.display_pin.as_deref().map(parse_new_pin).transpose()?;
    let defaults = provision::SetupSettings::default();
    let all_given = orientation.is_some()
        && sleep_time.is_some()
        && standby.is_some()
        && refresh.is_some()
        && new_pin.is_some();
    if interactive && !all_given {
        con.say("Display settings (press Enter for the default, in brackets):");
        if orientation.is_none() {
            orientation = ask_optional(
                con,
                "  Orientation (landscape or portrait)",
                if defaults.portrait {
                    "portrait"
                } else {
                    "landscape"
                },
                parse_orientation,
            )?;
        }
        if sleep_time.is_none() {
            sleep_time = ask_optional(
                con,
                "  Sleep after new content (off, minutes or H:MM, 5 minutes to 23:59)",
                &defaults.sleep_time.to_string(),
                crate::settings::parse_sleep_time,
            )?;
        }
        if standby.is_none() {
            standby = ask_optional(
                con,
                "  Network standby, to stay reachable while asleep (on/off)",
                if defaults.network_standby {
                    "on"
                } else {
                    "off"
                },
                parse_on_off,
            )?;
        }
        if refresh.is_none() {
            refresh = ask_optional(
                con,
                "  Screen protection time, when the screen is refreshed (HH:MM)",
                &format!(
                    "{:02}:{:02}",
                    defaults.daily_refresh.0, defaults.daily_refresh.1
                ),
                parse_hh_mm,
            )?;
        }
        if new_pin.is_none() {
            // Required, and typed twice since it can't be seen
            new_pin = Some(loop {
                let first =
                    con.ask_secret("  Display PIN to use from now on (6 digits, hidden): ")?;
                if let Err(e) = parse_new_pin(first.trim()) {
                    con.say(&format!("{e:#}"));
                    continue;
                }
                let again = con.ask_secret("  Enter the display PIN again: ")?;
                if again.trim() != first.trim() {
                    con.say("The PINs you entered do not match. Please try again.");
                    continue;
                }
                con.say("  Remember this PIN. If you forget it, you'll need to reset your device.");
                break first.trim().to_string();
            });
        }
    }
    if new_pin.is_none() {
        bail!("pass --display-pin (6 digits): the PIN the display asks from now on");
    }
    Ok(SetupChoices {
        settings: provision::SetupSettings {
            portrait: orientation.unwrap_or(defaults.portrait),
            sleep_time: sleep_time.unwrap_or(defaults.sleep_time),
            network_standby: standby.unwrap_or(defaults.network_standby),
            daily_refresh: refresh.unwrap_or(defaults.daily_refresh),
        },
        new_pin,
    })
}

fn valid_pin(pin: &str) -> bool {
    pin.len() == 6 && pin.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) async fn run(args: ProvisionArgs) -> Result<()> {
    let interactive = std::io::stdin().is_terminal();
    let mut con = Terminal;

    if args.list {
        let found = scan(args.scan_time).await?;
        if found.is_empty() {
            println!("No EMDX displays found over Bluetooth.");
        }
        for f in &found {
            println!("  {}", describe(f));
        }
        if found.iter().any(|f| !f.in_setup_mode()) {
            println!(
                "\nDisplays not in setup mode can be switched with `emdx pairing-mode -d <name>`."
            );
        }
        return Ok(());
    }

    // ── Which display ───────────────────────────────────────────────────────
    let mut display_name = None;
    // A display set up before shows no PIN: its pairing PIN is its display PIN
    let mut set_up_before = false;
    let address = match args.address.clone() {
        Some(a) => a,
        None => {
            let candidates: Vec<Found> = scan(args.scan_time)
                .await?
                .into_iter()
                .filter(Found::in_setup_mode)
                .collect();
            let chosen = match candidates.len() {
                0 => bail!(
                    "no display in Bluetooth pairing mode was found.\n   {}",
                    crate::settings::PAIRING_MODE_HELP
                ),
                1 => candidates[0].clone(),
                n if interactive => {
                    println!("Found {n} displays in setup mode:");
                    for (i, f) in candidates.iter().enumerate() {
                        println!("  {}. {}", i + 1, describe(f));
                    }
                    let answer = con.ask(&format!("Select the one to set up [1-{n}]: "))?;
                    let i = config::parse_choice(&answer, n).context("invalid choice")?;
                    candidates[i].clone()
                }
                _ => bail!("several displays are in setup mode; pass --address"),
            };
            println!("Selected {}", describe(&chosen));
            set_up_before = chosen.advert.is_some_and(|a| a.configured);
            display_name = display_name.or(chosen.name.clone());
            chosen.address
        }
    };

    // ── PIN ─────────────────────────────────────────────────────────────────
    let pin = match args.pairing_pin.clone() {
        Some(p) => p,
        None if interactive => loop {
            // Set up before, it is the display PIN: a secret, typed hidden
            let p = if set_up_before {
                con.ask_secret(
                    "Pairing PIN (this display was set up before and shows no PIN: use its \
                     display PIN, hidden): ",
                )?
                .trim()
                .to_string()
            } else {
                ask_required(
                    &mut con,
                    "Pairing PIN (the 6 digits under the QR code on the display)",
                    None,
                )?
            };
            if valid_pin(&p) {
                break p;
            }
            con.say("The PIN is 6 digits.");
        },
        None => bail!(
            "pass --pairing-pin (the pairing PIN: the 6 digits under the QR code on the display)"
        ),
    };
    if !valid_pin(&pin) {
        bail!("the PIN must be 6 digits");
    }
    if let Some(p) = &args.display_pin {
        if !valid_pin(p) {
            bail!("--display-pin must be 6 digits");
        }
    }

    if args.probe {
        return probe(&address, &pin).await;
    }

    // ── Network ─────────────────────────────────────────────────────────────
    // Given on the command line: the address is automatic unless --ip says
    // otherwise, so a scripted setup asks nothing
    let network_given = args.wired || args.poe_plus || args.wifi.is_some();
    let network = if args.wired || args.poe_plus {
        NetworkPlan::Wired { poe: args.poe_plus }
    } else if let Some(ssid) = &args.wifi {
        let password = match &args.wifi_password {
            Some(p) => p.clone(),
            None if interactive => {
                con.ask_secret("Wi-Fi password, hidden while you type [none: open network]: ")?
            }
            None => String::new(),
        };
        NetworkPlan::Wifi {
            ssid: ssid.clone(),
            password,
        }
    } else if interactive {
        match ask_optional(
            &mut con,
            "Network: wifi, wired (dongle on the data USB port) or poe+ (dongle on the power USB port)",
            "wifi",
            parse_network_kind,
        )?
        .flatten()
        {
            Some(poe) => NetworkPlan::Wired { poe },
            None => {
                println!("📶 Looking for Wi-Fi networks around this computer...");
                let scanned = {
                    let _waiting = emdx_controller::log::wait_spinner(None);
                    tokio::task::spawn_blocking(crate::wifi::scan)
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r)
                };
                let ssid = ask_ssid(&mut con, scanned)?;
                let password = con
                    .ask_secret("Wi-Fi password, hidden while you type [none: open network]: ")?;
                NetworkPlan::Wifi { ssid, password }
            }
        }
    } else {
        bail!("pass the network: --wifi <name> [--wifi-password …], --wired or --poe-plus");
    };
    if let NetworkPlan::Wifi { ssid, password } = &network {
        proto::wifi_data(ssid, password)?; // validate lengths before connecting
    }

    // ── IP settings ─────────────────────────────────────────────────────────
    let fixed_ip = match (&args.ip, &args.gateway) {
        (Some(ip), Some(gw)) => Some(StaticIp::parse(ip, None, gw, args.dns.as_deref())?),
        _ if interactive && !network_given => ask_address(&mut con)?,
        _ => None,
    };

    // ── Name to save under ──────────────────────────────────────────────────
    let path = config::default_path()?;
    let saved = config::load(&path)?;
    // The name was ours, not the user's: an earlier entry of this display keeps its own
    let mut name_suggested = false;
    // The name derived from the display's own (`em32dx-743d`), before any `-2`
    let mut base_name = String::new();
    let save_as = if args.no_save {
        None
    } else {
        // Set up before by emdx: its saved name (it replaces that entry when saved)
        let known = saved.name_by_bluetooth(&address).map(str::to_string);
        if let Some(name) = &known {
            println!("   Already saved as \"{name}\": it keeps that name unless you give another.");
        }
        base_name =
            config::suggest_name(display_name.as_deref().unwrap_or(config::LEGACY_NAME));
        let suggestion = known
            .clone()
            .unwrap_or_else(|| config::unique_name(&base_name, &saved));
        Some(match args.name.clone() {
            Some(n) => {
                config::validate_name(&n)?;
                n
            }
            None if interactive => {
                let n = ask_name(&mut con, &saved, Some(&suggestion), true)?;
                // Its saved name, announced as kept: never swapped for another
                name_suggested = n == suggestion && known.is_none();
                n
            }
            None => {
                name_suggested = known.is_none();
                suggestion
            }
        })
    };

    // ── Settings (the app's last setup pages) ───────────────────────────────
    let choices = setup_choices(&args, interactive, &mut con)?;

    let plan = Plan {
        pin,
        network,
        address: fixed_ip,
        // One name: in emdx and on the display
        device_name: args.device_name.clone().or_else(|| save_as.clone()),
        new_pin: choices.new_pin.clone(),
        settings: choices.settings,
    };
    let timing = Timing::default();
    let mut progress = |m: &str| println!("{m}");

    // ── Bluetooth phase ─────────────────────────────────────────────────────
    println!("🔗 Connecting to {address} over Bluetooth...");
    let link = DisplayLink::connect(&address, plan.pin.parse().ok(), Duration::from_secs(30)).await?;
    let mut ble = BleSession::new(link);
    let phase = provision::network_phase(&mut ble, &plan, timing, &mut progress).await;
    ble.into_link().close().await;
    let net = phase?;
    println!("🌐 The display is on the network at {}", net.ip);

    // ── MDC phase ───────────────────────────────────────────────────────────
    let (accept_flag, decline_flag) = (args.accept_terms, args.decline_terms);
    let mut accept = |url: &str| -> Result<bool> {
        println!("📄 Terms & conditions: {url}");
        if accept_flag {
            return Ok(true);
        }
        if decline_flag {
            println!("   Declined (--decline-terms).");
            return Ok(false);
        }
        if interactive {
            return confirm(
                &mut Terminal,
                "Do you accept the display's terms & conditions?",
                false,
            );
        }
        println!("   Not accepted (pass --accept-terms to accept them).");
        Ok(false)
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

    // ── Save ────────────────────────────────────────────────────────────────
    let mac = match done.mac.clone() {
        Some(m) => Some(m),
        None => discovery::lookup_mac(&host).await,
    };
    let mut save_as = save_as;
    if let Some(name) = save_as.as_mut() {
        let entry = DisplayEntry {
            host: host.clone(),
            pin: done.pin.clone(),
            mac: mac.clone(),
            bluetooth: Some(address.clone()),
        };
        // Re-read now: the setup took minutes, and `emdx serve` may have saved
        // something meanwhile. The same display saved before (same MAC or Bluetooth
        // address) is replaced, not saved twice, and keeps its name unless one was given.
        let replaced = config::update(&path, |saved| {
            // Saved more than once already: the plain name it would get, if it is one
            // of them, otherwise the first
            let earlier = saved.same_display(&entry, name);
            if name_suggested {
                if let Some(old) = earlier
                    .iter()
                    .find(|n| **n == base_name)
                    .or(earlier.first())
                {
                    *name = old.clone();
                }
            }
            saved.save_set_up(name, entry)
        })?;
        for old in &replaced {
            println!("   Replaces the earlier entry \"{old}\" (the same display)");
            // Its saved slideshow follows (when the new name has none)
            let root = crate::saved_slideshow::root(&path);
            let _ = crate::saved_slideshow::rename(&root, old, name);
            let _ = crate::saved_slideshow::remove(&root, old);
        }
        println!("💾 Saved as \"{name}\" — try `emdx -d {name} status`");
    }
    println!("🎉 Setup complete: {host}");
    if done.terms_accepted == Some(false) {
        println!(
            "ℹ️  The terms & conditions were not accepted; Samsung's online services stay off."
        );
    }

    // ── Identification image ────────────────────────────────────────────────
    if !args.no_placeholder {
        let target = Target {
            name: save_as.clone(),
            host: host.clone(),
            pin: done.pin.clone(),
            mac,
        };
        let (label, value) = plan.network.row();
        let title = save_as
            .or_else(|| display_name.clone())
            .unwrap_or_else(|| host.clone());
        println!("🖼  Showing the identification image...");
        let shown = async {
            let jpeg = crate::identification_image(&target, &title, Some((label, value))).await?;
            crate::push_image(&target, jpeg.clone(), "jpg", None).await?;
            crate::tell_serve(&target, jpeg).await;
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = shown {
            println!("⚠️  Could not show the identification image ({e:#}). Setup itself is done.");
        }
    }
    Ok(())
}

/// Connect, authorize and read — no setting is changed. The bond is removed on exit.
async fn probe(address: &str, pin: &str) -> Result<()> {
    println!("🔗 Connecting to {address} over Bluetooth...");
    let link = DisplayLink::connect(address, pin.parse().ok(), Duration::from_secs(30)).await?;
    println!("   MTU {}", emdx_controller::ble::session::Link::mtu(&link));
    let mut ble = BleSession::new(link);
    let result: Result<()> = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let auth = ble
            .authorize(pin)
            .await
            .context("Bluetooth authorization")?;
        println!("🔐 Authorization: {auth}");
        if !auth.is_ok() {
            bail!("authorization failed: {auth}");
        }
        let show = |label: &str, v: Result<String>| match v {
            Ok(v) => println!("   {label:<14} {v}"),
            Err(e) => println!("   {label:<14} error: {e:#}"),
        };
        show(
            "Status:",
            ble.device_status().await.map(|s| format!("{s:?}")),
        );
        show(
            "Address:",
            ble.network_address().await.map(|a| {
                format!(
                    "{}/{} gw {} dns {} (DHCP {})",
                    a.ip, a.prefix, a.gateway, a.dns, a.dhcp
                )
            }),
        );
        show("Wi-Fi name:", ble.wifi_ssid().await);
        show("PoE+:", ble.poe_available().await.map(|v| v.to_string()));
        show(
            "Enterprise:",
            ble.eap_supported().await.map(|v| v.to_string()),
        );
        Ok(())
    }
    .await;
    println!("🔌 Disconnecting (and removing the pairing)...");
    ble.into_link().close().await;
    result
}

#[cfg(test)]
mod wifi_choice_tests {
    use super::*;
    use crate::wifi::WifiNetwork;
    use std::collections::VecDeque;

    /// Answers from a list; everything asked or said is kept
    struct Script {
        answers: VecDeque<&'static str>,
        transcript: Vec<String>,
    }

    impl Console for Script {
        fn ask(&mut self, question: &str) -> Result<String> {
            self.transcript.push(question.to_string());
            self.answers
                .pop_front()
                .map(str::to_string)
                .context("ran out of answers")
        }
        fn say(&mut self, line: &str) {
            self.transcript.push(line.to_string());
        }
    }

    /// A console that picks with the arrow keys: the item at `index`
    struct Picker {
        index: usize,
        answers: VecDeque<&'static str>,
        shown: Vec<String>,
    }

    impl Console for Picker {
        fn ask(&mut self, question: &str) -> Result<String> {
            self.shown.push(question.to_string());
            self.answers.pop_front().map(str::to_string).context("ran out of answers")
        }
        fn say(&mut self, line: &str) {
            self.shown.push(line.to_string());
        }
        fn pick(&mut self, _title: &str, items: &[String], _selected: usize) -> Result<Option<usize>> {
            self.shown.extend(items.iter().cloned());
            Ok(Some(self.index))
        }
    }

    #[test]
    fn with_arrow_keys_a_network_or_another_one_is_picked() {
        let mut con = Picker { index: 1, answers: VecDeque::new(), shown: Vec::new() };
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Guest");
        assert_eq!(con.shown.len(), 4, "three networks and Other network…");
        assert!(con.shown[3].starts_with("Other network"));
        // Other network…: its name is typed
        let mut con = Picker { index: 3, answers: ["Hidden"].into(), shown: Vec::new() };
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Hidden");
    }

    fn script(answers: &[&'static str]) -> Script {
        Script {
            answers: answers.iter().copied().collect(),
            transcript: Vec::new(),
        }
    }

    fn net(ssid: &str, signal: u8, security: &str) -> WifiNetwork {
        WifiNetwork {
            ssid: ssid.into(),
            signal,
            security: security.into(),
            enterprise: false,
        }
    }

    fn found() -> Result<Vec<WifiNetwork>> {
        Ok(vec![net("Office", 80, "WPA2"), net("Guest", 40, ""), net("Lab", 10, "WPA3")])
    }

    #[test]
    fn enter_takes_the_strongest_and_a_number_picks() {
        let mut con = script(&[""]);
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Office");
        assert!(con.transcript.iter().any(|l| l.contains("2. Guest") && l.contains("open")));
        let mut con = script(&["3"]);
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Lab");
    }

    #[test]
    fn anything_else_is_the_name_itself() {
        let mut con = script(&["Hidden network"]);
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Hidden network");
        // Not one of the numbers: a name made of digits
        let mut con = script(&["42"]);
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "42");
    }

    #[test]
    fn without_a_scan_the_name_is_typed() {
        let mut con = script(&["Office"]);
        let refused = Err(anyhow::anyhow!("Scan Failed: Operation not permitted"));
        assert_eq!(ask_ssid(&mut con, refused).unwrap(), "Office");
        assert!(con.transcript.iter().any(|l| l.contains("No Wi-Fi list") && l.contains("not permitted")));

        let mut con = script(&["", "Office"]);
        assert_eq!(ask_ssid(&mut con, Ok(Vec::new())).unwrap(), "Office", "required: asked again");
        assert!(con.transcript.iter().any(|l| l.contains("No 2.4 GHz Wi-Fi network found")));
    }

    #[test]
    fn enterprise_networks_are_flagged_and_can_t_be_picked() {
        let mut enterprise = net("Corp", 90, "WPA2");
        enterprise.enterprise = true;
        let found = || Ok(vec![enterprise.clone(), net("Office", 70, "WPA2")]);
        let mut con = script(&["2"]);
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Office");
        assert!(con.transcript.iter().any(|l| l.contains("Corp") && l.contains("not supported")));
        // Its number is refused, asked again; Enter takes the first one that works
        let mut con = script(&["1", ""]);
        assert_eq!(ask_ssid(&mut con, found()).unwrap(), "Office");
        assert!(con.transcript.iter().any(|l| l.contains("pick another")));
        // With the arrow keys too
        let mut picks = [0usize, 1].into_iter();
        let mut con2 = Picker2 { picks: &mut picks, said: Vec::new() };
        assert_eq!(ask_ssid(&mut con2, found()).unwrap(), "Office");
        assert!(con2.said.iter().any(|l| l.contains("pick another")));
    }

    /// Picks with the arrow keys from a list of choices, in turn
    struct Picker2<'a> {
        picks: &'a mut dyn Iterator<Item = usize>,
        said: Vec<String>,
    }

    impl Console for Picker2<'_> {
        fn ask(&mut self, _question: &str) -> Result<String> {
            bail!("not asked")
        }
        fn say(&mut self, line: &str) {
            self.said.push(line.to_string());
        }
        fn pick(&mut self, _title: &str, _items: &[String], _selected: usize) -> Result<Option<usize>> {
            Ok(self.picks.next())
        }
    }

    #[test]
    fn network_names_can_t_drive_the_terminal() {
        let mut con = script(&["1"]);
        let evil = net("Free\x1b[2JWi-Fi", 80, "WPA2");
        // The real name goes to the display; what is shown is harmless
        assert_eq!(ask_ssid(&mut con, Ok(vec![evil])).unwrap(), "Free\x1b[2JWi-Fi");
        assert!(con.transcript.iter().all(|l| !l.contains('\x1b')));
    }

    #[test]
    fn signal_shows_as_bars() {
        assert_eq!(signal_bars(80), "▂▄▆█ 80%");
        assert_eq!(signal_bars(30), "▂▄·· 30%");
        assert_eq!(signal_bars(0), "▂··· 0%");
    }
}
