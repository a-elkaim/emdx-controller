mod accounts;
mod config;
mod fanout;
mod history;
// Only `emdx setup` (Bluetooth) picks from a list
#[cfg_attr(not(feature = "ble"), allow(dead_code))]
mod picker;
#[cfg(feature = "ble")]
mod provision;
mod saved_slideshow;
mod serve;
mod settings;
mod setup;
mod thumbnail;
mod wifi;

use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};

use emdx_controller::{
    cms, content, discovery, local_ip, mdc,
    mdc::Device,
    placeholder, schedule, slideshow, wol,
};

use config::{CliConfig, Target};

#[derive(Parser)]
#[command(
    name = "emdx",
    version,
    about = "Control Samsung EMDX e-paper displays from the command line"
)]
struct Cli {
    /// Saved display to use (default: the default display, see `emdx displays`)
    #[arg(short, long, global = true, env = "EMDX_DISPLAY")]
    display: Option<String>,
    /// Folder of the saved displays, accounts, thumbnails, etc. (default: the one of
    /// EMDX_CONFIG, else emdx's folder in your user settings); created if needed
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<std::path::PathBuf>,
    /// More diagnostic detail: -v info, -vv debug, -vvv trace (or set EMDX_LOG,
    /// e.g. EMDX_LOG=debug or EMDX_LOG=emdx_controller::mdc=trace)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Hide progress lines and all but error messages
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Also append everything (progress + diagnostics) to this file, for bug reports
    #[arg(long, global = true, env = "EMDX_LOG_FILE", value_name = "PATH")]
    log_file: Option<std::path::PathBuf>,
    /// Send images over plain HTTP (port 6868) instead of HTTPS with a certificate
    /// handed to the display (port 6869), like the app with "Secure Mobile CMS" off
    #[arg(long, global = true, env = "EMDX_CONTENT_HTTP")]
    content_http: bool,
    #[command(subcommand)]
    command: Command,
}

/// Connection flags; anything omitted comes from the saved display.
#[derive(Args, Debug)]
struct DeviceArgs {
    /// Display IP address (overrides the saved display)
    #[arg(long)]
    host: Option<String>,
    /// Display PIN, e.g. 000000 (overrides the saved display)
    #[arg(long)]
    display_pin: Option<String>,
    /// MAC address for Wake-on-LAN (overrides the saved display)
    #[arg(long)]
    mac: Option<String>,
}

impl DeviceArgs {
    fn target(self, display: Option<&str>, saved: &CliConfig) -> Result<Target> {
        config::resolve(display, self.host, self.display_pin, self.mac, saved)
    }
}

#[derive(Subcommand)]
enum Command {
    /// Add a display that is already on the network (scan, or enter IP and PIN)
    Add {
        /// Name for the display (manual mode), e.g. "lobby"
        name: Option<String>,
        /// Scan the network without asking first
        #[arg(long, conflicts_with = "manual")]
        scan: bool,
        /// Enter the name, IP, MAC and display PIN by hand (implied by --host/--display-pin/--mac)
        #[arg(long)]
        manual: bool,
        /// Display IP address (manual mode)
        #[arg(long)]
        host: Option<String>,
        /// Display PIN (manual mode): the one chosen during its setup
        #[arg(long)]
        display_pin: Option<String>,
        /// MAC address for Wake-on-LAN (manual mode)
        #[arg(long)]
        mac: Option<String>,
        /// Make this the default display
        #[arg(long)]
        default: bool,
        /// Save without first checking that the display accepts the PIN
        #[arg(long)]
        no_verify: bool,
        /// Print the saved displays and exit (same as `emdx displays`)
        #[arg(long)]
        show: bool,
    },
    /// List, rename, remove saved displays or change the default
    Displays {
        #[command(subcommand)]
        action: Option<DisplaysAction>,
    },
    /// Show an image on a display
    ShowImage {
        #[command(flatten)]
        device: DeviceArgs,
        /// Path to the image file
        #[arg(long)]
        image: PathBuf,
        /// Local IP the display should download from (default: auto)
        #[arg(long)]
        local_ip: Option<String>,
        /// Fill the whole screen: zoom in and crop the edges of an image that isn't the
        /// screen's shape (default: show it whole, centred, with borders)
        #[arg(long)]
        fill: bool,
    },
    /// Show images in turn, changing every `--every` (a slideshow the display
    /// runs on its own, like the ePaper app's playlists)
    Slideshow {
        #[command(flatten)]
        device: DeviceArgs,
        /// An image, in the order shown; repeat for each slide
        #[arg(long = "image", required = true, num_args = 1)]
        images: Vec<PathBuf>,
        /// Time each image stays on screen: minutes (30), hours (2h) or 1:30, from
        /// 5 minutes to 24 hours
        #[arg(long)]
        every: String,
        /// Name shown for it on the display's side
        #[arg(long, default_value = "emdx slideshow")]
        name: String,
        /// Local IP the display should download from (default: auto)
        #[arg(long)]
        local_ip: Option<String>,
        /// Fill the whole screen: zoom in and crop the edges of an image that isn't the
        /// screen's shape (default: show it whole, centred, with borders)
        #[arg(long)]
        fill: bool,
    },
    /// Show a different image at set times of day, every day (a schedule the display
    /// runs on its own, like the ePaper app's schedules)
    ///
    /// Each `--at` is a start time and the image shown from then until the next one.
    Schedule {
        #[command(flatten)]
        device: DeviceArgs,
        /// A start time (HH:MM) and the image shown from then on; repeat per entry
        #[arg(long = "at", required = true, num_args = 2, value_names = ["TIME", "IMAGE"])]
        at: Vec<String>,
        /// Name shown for it on the display's side
        #[arg(long, default_value = "emdx schedule")]
        name: String,
        /// Local IP the display should download from (default: auto)
        #[arg(long)]
        local_ip: Option<String>,
        /// Fill the whole screen: zoom in and crop the edges of an image that isn't the
        /// screen's shape (default: show it whole, centred, with borders)
        #[arg(long)]
        fill: bool,
    },
    /// Ask a display to upload a thumbnail of what it is showing
    ///
    /// The ePaper app never pulls a thumbnail: it sends the display a callback URL (MDC
    /// 0xC7 sub 0x54) and the display POSTs a multipart upload back to it. This command
    /// runs that receiver, sends the request, and saves the image.
    Thumbnail(thumbnail::ThumbnailArgs),
    /// Set up a new or factory-reset display over Bluetooth (network, settings, PIN)
    ///
    /// The display must be in pairing mode: press the Bluetooth button on the back of the
    /// screen, the LED blinks blue. If nothing happens, the display is asleep: press its
    /// power button first (the LED turns green while it wakes up), then the Bluetooth
    /// button; the LED should blink blue.
    ///
    /// The pairing PIN is shown under the QR code on a new or factory-reset display. A
    /// display that was set up before shows no PIN: its pairing PIN is its display PIN.
    #[cfg(feature = "ble")]
    Setup(provision::ProvisionArgs),
    /// Change the display PIN on the display itself, then save it
    ChangePin {
        #[command(flatten)]
        device: DeviceArgs,
        /// The new PIN (6 digits); asked twice, hidden, when omitted
        #[arg(long)]
        new_pin: Option<String>,
    },
    /// Put a configured display in Bluetooth pairing mode (to set it up again)
    #[command(alias = "enable-ble")]
    PairingMode {
        #[command(flatten)]
        device: DeviceArgs,
        /// Value sent with the request (the ePaper app's default; meaning unconfirmed)
        #[arg(long, default_value_t = settings::PAIRING_MODE_VALUE)]
        value: u16,
    },
    /// Factory reset a display (back to its setup screen, everything erased), then remove it from emdx
    FactoryReset {
        #[command(flatten)]
        device: DeviceArgs,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Reset the display to default settings and delete its content (`defaults` or
    /// `all`, the app's "Reset All"), or only its settings (`settings`)
    Reset {
        #[command(flatten)]
        device: DeviceArgs,
        /// `defaults`/`all`: settings back to default and stored content deleted; `settings`: settings only
        #[arg(value_enum)]
        what: ResetArg,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Search the local network for EMDX displays; saved displays found at a new
    /// address (matched by MAC) get their address updated
    Discover {
        /// Search duration in seconds
        #[arg(long, default_value_t = 4)]
        timeout: u64,
    },
    /// Wake the display via Wake-on-LAN
    Wake {
        /// MAC address (overrides the saved display)
        #[arg(long)]
        mac: Option<String>,
        /// Wake every saved display
        #[arg(long, conflicts_with = "mac")]
        all: bool,
    },
    /// Sleep now, like the app's "Sleep" (no setting is changed). In deep sleep mode
    /// (network standby off, see `sleep-mode`) only its power button wakes it again
    Sleep {
        #[command(flatten)]
        device: DeviceArgs,
        /// Power off every saved display
        #[arg(long, conflicts_with_all = ["host", "display_pin", "mac"])]
        all: bool,
    },
    /// Show or set what the display plays (images from emdx need `mobile`)
    ContentPlayer {
        #[command(flatten)]
        device: DeviceArgs,
        /// New source; omit to show the current one
        #[arg(value_enum)]
        source: Option<PlayerSource>,
    },
    /// Show or set how long the display stays awake after new content
    SleepTime {
        #[command(flatten)]
        device: DeviceArgs,
        /// `off`, minutes (45) or hours and minutes (1:30), from 5 minutes to 23:59;
        /// omit to show the current one
        value: Option<String>,
    },
    /// Show or set whether the display sleeps as soon as new content is shown
    SleepAfterUpdate {
        #[command(flatten)]
        device: DeviceArgs,
        /// `on` or `off`; omit to show the current state
        value: Option<String>,
    },
    /// Show or set the screen protection time (HH:MM), or refresh now (`now`): the
    /// screen is refreshed at that time to prevent ghost images (every 3 days according
    /// to the ePaper app)
    DailyRefresh {
        #[command(flatten)]
        device: DeviceArgs,
        /// `HH:MM` or `now`; omit to show the next scheduled refresh
        value: Option<String>,
    },
    /// Show or set the sleep mode, as in the ePaper app: `sleep` (Wake-on-LAN wakes it),
    /// `deep-sleep` (only its power button wakes it) or `off` (never sleeps)
    SleepMode {
        #[command(flatten)]
        device: DeviceArgs,
        /// `sleep`, `deep-sleep` or `off`; omit to show the current one
        value: Option<String>,
    },
    /// Show or set network standby (whether the display stays reachable asleep)
    NetworkStandby {
        #[command(flatten)]
        device: DeviceArgs,
        /// `on` or `off`; omit to show the current state
        value: Option<String>,
    },
    /// Show or turn PoE+ on or off (power and data over one Ethernet cable, through a
    /// PoE+ dongle on the power USB port). It can only be turned on directly when the
    /// display is on the wired network: a display on Wi-Fi is set up again with `emdx
    /// setup --poe-plus`, and `poe-plus on` offers to put it in pairing mode for that
    /// (as the ePaper app does). Turning it off on the wired network is confirmed
    /// first: the display may lose its connection.
    #[command(name = "poe-plus", alias = "poe")]
    PoePlus {
        #[command(flatten)]
        device: DeviceArgs,
        /// `on` or `off`; omit to show the current state
        value: Option<String>,
        /// Turn PoE+ off without asking, even on the wired network
        #[arg(long)]
        yes: bool,
    },
    /// Developer check: read the display's factory menu (the items it offers, or one
    /// item's value and choices). Read-only: nothing is set or executed.
    #[command(hide = true)]
    FactoryMenu {
        #[command(flatten)]
        device: DeviceArgs,
        /// An item id from the list: read its current value and its choices
        #[arg(long)]
        item: Option<u32>,
    },
    /// Erase the images and content stored on the display (the app's "Empty storage");
    /// the screen then shows its stock wallpaper
    EmptyStorage {
        #[command(flatten)]
        device: DeviceArgs,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Show the display's name and details on it, to tell displays apart
    Identify {
        #[command(flatten)]
        device: DeviceArgs,
        /// Save the image to this file instead of sending it
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Show or set the screen orientation
    Orientation {
        #[command(flatten)]
        device: DeviceArgs,
        /// New orientation; omit to show the current one
        #[arg(value_enum)]
        orientation: Option<OrientationArg>,
    },
    /// Show or set the background colour (the six the ePaper app offers)
    BackgroundColor {
        #[command(flatten)]
        device: DeviceArgs,
        /// New colour; omit to show the current one
        #[arg(value_enum)]
        colour: Option<BackgroundColorArg>,
    },
    /// Run the web UI (same displays and features as the CLI)
    Serve(serve::ServeArgs),
    /// Accounts of the web UI: once one exists, `emdx serve` asks for a login and
    /// its history records who did what (the CLI itself never asks)
    Users {
        #[command(subcommand)]
        action: accounts::UsersCommand,
    },
    /// Internal: scan Wi-Fi networks and print them as one marked JSON line. `emdx
    /// serve` runs it as a child process, so the scan library's own terminal output
    /// can be captured and logged properly.
    #[command(name = "__wifi-scan", hide = true)]
    WifiScan,
    /// Get display status (power, battery, info)
    Status {
        #[command(flatten)]
        device: DeviceArgs,
        /// Show the status of every saved display
        #[arg(long, conflicts_with_all = ["host", "display_pin", "mac"])]
        all: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum PlayerSource {
    /// Images sent by emdx or the ePaper app (MobileCMS)
    Mobile,
    Usb,
    Vxt,
    CustomApp,
}

impl PlayerSource {
    fn value(self) -> u8 {
        use emdx_controller::mdc::content_player as cp;
        match self {
            Self::Mobile => cp::MOBILE_CMS,
            Self::Usb => cp::USB,
            Self::Vxt => cp::VXT,
            Self::CustomApp => cp::CUSTOM_APP,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ResetArg {
    /// Only the app's "Reset Settings" (on an EM32DX: the sleep time and the background
    /// colour); content is kept
    Settings,
    /// Settings back to default and the stored content deleted (the app's "Reset All";
    /// also `defaults`)
    #[value(alias = "defaults")]
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum OrientationArg {
    Landscape,
    Portrait,
}

/// The background colours the ePaper app can set (`0x21/0x90`); the display has no
/// other colours, so emdx sends no other values.
#[derive(Clone, Copy, clap::ValueEnum)]
enum BackgroundColorArg {
    White,
    /// The app's near-black (`#121212` swatch)
    Black,
    Red,
    Green,
    Blue,
    /// The app's yellow (`#ffd700` swatch)
    Yellow,
}

impl BackgroundColorArg {
    fn value(self) -> u8 {
        use emdx_controller::mdc::bg_color as c;
        match self {
            Self::White => c::WHITE,
            Self::Black => c::BLACK,
            Self::Red => c::RED,
            Self::Green => c::GREEN,
            Self::Blue => c::BLUE,
            Self::Yellow => c::YELLOW,
        }
    }
}

impl OrientationArg {
    pub(crate) fn is_portrait(self) -> bool {
        self == Self::Portrait
    }
}

#[derive(Subcommand)]
enum DisplaysAction {
    /// List saved displays (the default is marked with *)
    List,
    /// Make a saved display the default
    Default { name: String },
    /// Forget a saved display
    Remove { name: String },
    /// Rename a saved display
    Rename { from: String, to: String },
    /// Change a saved display's address, saved PIN or MAC (locally; does not change
    /// anything on the display — see `change-pin` to change the PIN on the display)
    Edit {
        name: String,
        /// New IP address or hostname
        #[arg(long)]
        host: Option<String>,
        /// New saved PIN (6 digits; only the value emdx stores, not the display's)
        #[arg(long)]
        pin: Option<String>,
        /// New MAC address, or "" to clear it
        #[arg(long)]
        mac: Option<String>,
    },
}

/// Colours, the wait spinner and the arrow-key list use escape codes: Windows
/// Terminal understands them already, the classic console only once asked to.
/// Nothing changes when the output is not a console (redirected to a file).
#[cfg(windows)]
fn enable_escape_codes() {
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: reads and sets the mode of this process's own standard handles;
        // GetConsoleMode fails (and nothing is set) when one isn't a console
        unsafe {
            let handle = GetStdHandle(which);
            let mut mode = 0;
            if GetConsoleMode(handle, &mut mode) != 0 {
                SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();
    #[cfg(windows)]
    enable_escape_codes();
    let cli = Cli::parse();
    // Set logging up first, so every later line (and any error) is captured.
    if let Err(e) = emdx_controller::log::init(emdx_controller::log::Options {
        verbose: cli.verbose,
        quiet: cli.quiet,
        file: cli.log_file.clone(),
        console_banner: matches!(cli.command, Command::Serve(_)),
        console_thread: matches!(cli.command, Command::Serve(_)),
    }) {
        eprintln!("❌ {e:#}");
        std::process::exit(1);
    }
    if let Err(e) = run(cli).await {
        tracing::error!("{e:#}");
        emdx_controller::log::flush_console();
        std::process::exit(1);
    }
    emdx_controller::log::flush_console();
}

/// Saved settings. An unreadable file is reported but doesn't block
/// commands that pass explicit flags.
fn saved_config() -> CliConfig {
    let Ok(path) = config::default_path() else {
        return CliConfig::default();
    };
    config::load(&path).unwrap_or_else(|e| {
        eprintln!("⚠️  Ignoring saved settings: {e:#}");
        CliConfig::default()
    })
}

pub(crate) fn label(t: &Target) -> String {
    match &t.name {
        Some(name) => format!("\"{name}\" ({})", t.host),
        None => t.host.clone(),
    }
}

async fn run(cli: Cli) -> Result<()> {
    if let Some(dir) = &cli.config_dir {
        config::use_dir(dir)?;
    }
    emdx_controller::cms::set_plain_http(cli.content_http);
    // One certificate for every emdx process: the display trusts only the last one pushed
    if let Ok(path) = config::default_path() {
        emdx_controller::thumbnail::CmsCert::keep_in(path.with_file_name("cms-server.pem"));
    }
    let display = cli.display.as_deref();
    match cli.command {
        Command::Add {
            name,
            scan,
            manual,
            host,
            display_pin,
            mac,
            default,
            no_verify,
            show,
        } => {
            if show {
                return list_displays();
            }
            let opts = setup::Options {
                name: name.or(cli.display.clone()),
                host,
                display_pin,
                mac,
                mode: match (scan, manual) {
                    (true, _) => Some(setup::Mode::Scan),
                    (_, true) => Some(setup::Mode::Manual),
                    _ => None,
                },
                make_default: default,
                verify: !no_verify,
                interactive: std::io::stdin().is_terminal(),
            };
            run_setup(&opts).await.map(drop)
        }
        Command::Displays { action } => manage_displays(action.unwrap_or(DisplaysAction::List)),
        Command::Discover { timeout } => discover(timeout).await,
        Command::Serve(args) => serve::run(args).await,
        Command::Users { action } => accounts::run(action),
        Command::WifiScan => {
            wifi::print_scan();
            Ok(())
        }
        #[cfg(feature = "ble")]
        Command::Setup(args) => provision::run(args).await,
        command => {
            let saved = ensure_display(&command, display).await?;
            match command {
                Command::ShowImage {
                    device,
                    image,
                    local_ip,
                    fill,
                } => show_image(device.target(display, &saved)?, &image, local_ip, fill).await,
                Command::Slideshow {
                    device,
                    images,
                    every,
                    name,
                    local_ip,
                    fill,
                } => {
                    let device = device.target(display, &saved)?;
                    slideshow(&device, &images, &every, &name, local_ip, fill).await
                }
                Command::Schedule {
                    device,
                    at,
                    name,
                    local_ip,
                    fill,
                } => {
                    let device = device.target(display, &saved)?;
                    schedule_cmd(&device, &at, &name, local_ip, fill).await
                }
                Command::Thumbnail(args) => thumbnail::run(args, display, &saved).await,
                Command::Wake { all: true, .. } => {
                    on_all(display, &saved, "Waking", |t| async move { wake(&t).await }).await
                }
                Command::Wake { mac, all: false } => {
                    let mac = config::resolve_mac(display, mac, &saved)?;
                    // The saved display with this MAC also gets the app's wake-up key
                    let host = saved
                        .targets()
                        .into_iter()
                        .find(|t| {
                            t.mac.as_deref().is_some_and(|m| {
                                discovery::normalize_mac(m) == discovery::normalize_mac(&mac)
                            })
                        })
                        .map(|t| t.host);
                    emdx_controller::say!("🔄 Sending Wake-on-LAN to {mac}...");
                    wol::wake(&mac, host.as_deref()).await?;
                    emdx_controller::say!("✅ Magic packet sent");
                    emdx_controller::say!("   {WAKE_LIMITS}");
                    Ok(())
                }
                Command::Sleep { all: true, .. } => {
                    on_all(display, &saved, "Powering off", |t| async move {
                        sleep(&t).await
                    })
                    .await
                }
                Command::Sleep { device, all: false } => {
                    let device = device.target(display, &saved)?;
                    emdx_controller::say!("🔄 Connecting to {}...", label(&device));
                    for line in sleep(&device).await? {
                        println!("{line}");
                    }
                    Ok(())
                }
                Command::Status { all: true, .. } => {
                    on_all(
                        display,
                        &saved,
                        "Checking",
                        |t| async move { status(&t).await },
                    )
                    .await
                }
                Command::Status { device, all: false } => {
                    let device = device.target(display, &saved)?;
                    for line in status(&device).await? {
                        println!("{line}");
                    }
                    Ok(())
                }
                Command::SleepTime { device, value } => {
                    let device = device.target(display, &saved)?;
                    settings::sleep_time(&device, value.as_deref()).await
                }
                Command::DailyRefresh { device, value } => {
                    let device = device.target(display, &saved)?;
                    settings::daily_refresh(&device, value.as_deref()).await
                }
                Command::NetworkStandby { device, value } => {
                    let device = device.target(display, &saved)?;
                    settings::network_standby(&device, value.as_deref()).await
                }
                Command::FactoryMenu { device, item } => {
                    let device = device.target(display, &saved)?;
                    let mut s = settings::connect(&device).await?;
                    let queries = match item {
                        None => vec![("Items (id:name:type…)", "0:1:2:0".to_string())],
                        Some(id) => vec![
                            ("Current value", format!("{id}:1:1:0")),
                            ("Choices", format!("{id}:1:2:0")),
                        ],
                    };
                    for (label, q) in queries {
                        match s.factory_menu_read(&q).await {
                            Ok(v) => println!("{label} [{q}]: {v}"),
                            Err(e) => println!("{label} [{q}]: error: {e}"),
                        }
                    }
                    s.close().await;
                    Ok(())
                }
                Command::PoePlus { device, value, yes } => {
                    let device = device.target(display, &saved)?;
                    settings::poe_plus(&device, value.as_deref(), yes).await
                }
                Command::SleepAfterUpdate { device, value } => {
                    let device = device.target(display, &saved)?;
                    settings::sleep_after_update(&device, value.as_deref()).await
                }
                Command::SleepMode { device, value } => {
                    let device = device.target(display, &saved)?;
                    settings::sleep_mode(&device, value.as_deref()).await
                }
                Command::EmptyStorage { device, yes } => {
                    let device = device.target(display, &saved)?;
                    settings::empty_storage(&device, yes).await
                }
                Command::Identify { device, output } => {
                    let device = device.target(display, &saved)?;
                    let title = device.name.clone().unwrap_or_else(|| device.host.clone());
                    let jpeg = identification_image(&device, &title, None).await?;
                    match output {
                        Some(path) => {
                            std::fs::write(&path, &jpeg)
                                .with_context(|| format!("writing {}", path.display()))?;
                            println!("💾 Saved {}", path.display());
                            Ok(())
                        }
                        None => {
                            push_image(&device, jpeg.clone(), "jpg", None).await?;
                            tell_serve(&device, jpeg).await;
                            Ok(())
                        }
                    }
                }
                Command::Orientation {
                    device,
                    orientation,
                } => {
                    let device = device.target(display, &saved)?;
                    let mut s = settings::connect(&device).await?;
                    // Set: say what the display acknowledged. Reading it back right
                    // away can still give the old value while the screen turns.
                    if let Some(o) = orientation {
                        let sent = s.set_portrait(o.is_portrait()).await;
                        s.close().await;
                        sent?;
                        println!(
                            "✅ Orientation set to {} (the screen turns in a few seconds)",
                            if o.is_portrait() { "portrait" } else { "landscape" }
                        );
                        return Ok(());
                    }
                    let portrait = s.portrait().await;
                    s.close().await;
                    println!(
                        "Orientation: {}",
                        if portrait? { "portrait" } else { "landscape" }
                    );
                    Ok(())
                }
                Command::BackgroundColor { device, colour } => {
                    let device = device.target(display, &saved)?;
                    let mut s = settings::connect(&device).await?;
                    // Set: say what the display acknowledged. Reading it back right
                    // away still gives the old colour while the screen redraws.
                    if let Some(c) = colour {
                        let sent = s.set_background_color(c.value()).await;
                        s.close().await;
                        sent?;
                        println!(
                            "✅ Background colour set to {} (the screen redraws in a few seconds)",
                            mdc::bg_color::name(c.value()).unwrap_or("?")
                        );
                        return Ok(());
                    }
                    let colour = s.background_color().await;
                    s.close().await;
                    let colour = colour?;
                    println!(
                        "Background colour: {}",
                        mdc::bg_color::name(colour).unwrap_or(&format!("unknown ({colour})"))
                    );
                    Ok(())
                }
                Command::ContentPlayer { device, source } => {
                    let device = device.target(display, &saved)?;
                    content_player(&device, source).await
                }
                Command::PairingMode { device, value } => {
                    let device = device.target(display, &saved)?;
                    settings::pairing_mode(&device, value).await
                }
                Command::ChangePin { device, new_pin } => {
                    let device = device.target(display, &saved)?;
                    change_pin(&device, new_pin).await
                }
                Command::FactoryReset { device, yes } => {
                    let device = device.target(display, &saved)?;
                    let name = device.name.clone();
                    settings::factory_reset(&device, yes).await?;
                    // Drop its saved slideshow too — but only if factory_reset actually
                    // removed it (it returns Ok and keeps it when the user declines).
                    if let (Some(name), Ok(path)) = (name, config::default_path()) {
                        let gone = config::load(&path)
                            .map(|c| !c.displays.contains_key(&name))
                            .unwrap_or(false);
                        if gone {
                            let _ = saved_slideshow::remove(&saved_slideshow::root(&path), &name);
                        }
                    }
                    Ok(())
                }
                Command::Reset { device, what, yes } => {
                    let device = device.target(display, &saved)?;
                    let kind = match what {
                        ResetArg::Settings => mdc::ResetKind::Settings,
                        ResetArg::All => mdc::ResetKind::All,
                    };
                    settings::reset(&device, kind, yes).await
                }
                #[cfg(feature = "ble")]
                Command::Setup(_) => unreachable!("handled above"),
                Command::Add { .. }
                | Command::Displays { .. }
                | Command::Discover { .. }
                | Command::Serve(_)
                | Command::Users { .. }
                | Command::WifiScan => {
                    unreachable!("handled above")
                }
            }
        }
    }
}

fn list_displays() -> Result<()> {
    let path = config::default_path()?;
    let saved = config::load(&path)?;
    if saved.displays.is_empty() {
        println!(
            "No displays saved yet ({}). Add one with `emdx add`, or set up a new one with `emdx setup`.",
            path.display()
        );
        return Ok(());
    }
    let default = saved.default_name();
    let width = saved.names().iter().map(|n| n.len()).max().unwrap_or(0);
    let pin_width = saved
        .displays
        .values()
        .map(|d| d.pin.len())
        .max()
        .unwrap_or(0);
    println!("Saved displays ({}):", path.display());
    for (name, d) in &saved.displays {
        println!(
            "  {} {name:<width$}  {:<15}  PIN {:<pin_width$}  MAC {}",
            if Some(name.as_str()) == default {
                "*"
            } else {
                " "
            },
            d.host,
            config::mask_pin(&d.pin),
            d.mac.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

fn manage_displays(action: DisplaysAction) -> Result<()> {
    if let DisplaysAction::List = action {
        return list_displays();
    }
    let path = config::default_path()?;
    let mut saved = config::load(&path)?;
    match action {
        DisplaysAction::List => unreachable!("handled above"),
        DisplaysAction::Default { name } => {
            saved.set_default(&name)?;
            println!("⭐ \"{name}\" is now the default display");
        }
        DisplaysAction::Remove { name } => {
            saved.remove(&name)?;
            let _ = saved_slideshow::remove(&saved_slideshow::root(&path), &name);
            println!("🗑  Removed \"{name}\"");
            if let Some(d) = saved.default_name() {
                println!("   Default display: \"{d}\"");
            }
        }
        DisplaysAction::Rename { from, to } => {
            saved.rename(&from, &to)?;
            let _ = saved_slideshow::rename(&saved_slideshow::root(&path), &from, &to);
            println!("✏️  Renamed \"{from}\" → \"{to}\"");
        }
        DisplaysAction::Edit {
            name,
            host,
            pin,
            mac,
        } => {
            let entry = saved
                .displays
                .get_mut(&name)
                .with_context(|| format!("unknown display {name:?}"))?;
            let mut changed = Vec::new();
            if let Some(h) = host.map(|h| h.trim().to_string()).filter(|h| !h.is_empty()) {
                entry.host = h;
                changed.push("address");
            }
            if let Some(p) = pin.filter(|p| !p.is_empty()) {
                config::validate_pin(&p)?;
                entry.pin = p;
                changed.push("saved PIN");
            }
            if let Some(m) = mac {
                entry.mac = Some(m.trim().to_string()).filter(|m| !m.is_empty());
                changed.push("MAC address");
            }
            if changed.is_empty() {
                bail!("nothing to change: pass --host, --pin and/or --mac");
            }
            println!("✏️  Updated the {} for \"{name}\"", changed.join(", "));
        }
    }
    config::save(&path, &saved)
}

/// Run the setup dialog against the real terminal and network, saving to
/// the settings file after every added display. Returns the updated settings.
async fn run_setup(opts: &setup::Options) -> Result<CliConfig> {
    let path = config::default_path()?;
    let mut saved = config::load(&path)?;
    let mut save = |c: &CliConfig| config::save(&path, c);
    let added = setup::run(
        &mut setup::Terminal,
        &mut setup::Network,
        &mut saved,
        &mut save,
        opts,
    )
    .await?;
    if !added.is_empty() {
        println!("Settings: {}", path.display());
    }
    Ok(saved)
}

/// Settings for a display command. With nothing saved and no connection
/// flags, start setup first (when there is a terminal to ask questions).
async fn ensure_display(command: &Command, display: Option<&str>) -> Result<CliConfig> {
    let saved = saved_config();
    let has_flags = match command {
        Command::ShowImage { device, .. }
        | Command::Slideshow { device, .. }
        | Command::Schedule { device, .. }
        | Command::Sleep { device, .. }
        | Command::ContentPlayer { device, .. }
        | Command::Orientation { device, .. }
        | Command::BackgroundColor { device, .. }
        | Command::Identify { device, .. }
        | Command::PairingMode { device, .. }
        | Command::ChangePin { device, .. }
        | Command::Reset { device, .. }
        | Command::FactoryReset { device, .. }
        | Command::SleepTime { device, .. }
        | Command::DailyRefresh { device, .. }
        | Command::NetworkStandby { device, .. }
        | Command::PoePlus { device, .. }
        | Command::FactoryMenu { device, .. }
        | Command::SleepMode { device, .. }
        | Command::SleepAfterUpdate { device, .. }
        | Command::EmptyStorage { device, .. }
        | Command::Status { device, .. } => device.host.is_some(),
        Command::Thumbnail(args) => args.device.host.is_some(),
        Command::Wake { mac, .. } => mac.is_some(),
        _ => true,
    };
    if !saved.displays.is_empty()
        || has_flags
        || display.is_some()
        || !std::io::stdin().is_terminal()
    {
        return Ok(saved);
    }
    println!("No display is set up yet — let's add one.\n");
    let opts = setup::Options {
        verify: true,
        interactive: true,
        ..setup::Options::default()
    };
    let saved = run_setup(&opts).await?;
    if saved.displays.is_empty() {
        bail!("no display was added");
    }
    println!();
    Ok(saved)
}

/// Run `action` on every saved display (`--all`) and print a grouped report.
async fn on_all<F, Fut>(
    display: Option<&str>,
    saved: &CliConfig,
    verb: &str,
    action: F,
) -> Result<()>
where
    F: Fn(Target) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<String>>> + Send + 'static,
{
    if display.is_some() {
        bail!("--all can't be combined with --display");
    }
    let targets = saved.targets();
    if targets.is_empty() {
        bail!("no displays saved: run `emdx add`");
    }
    println!(
        "🔄 {verb} {} display{}...\n",
        targets.len(),
        if targets.len() == 1 { "" } else { "s" }
    );
    let outcomes = fanout::run_all(targets, action).await;
    let (text, failed) = fanout::report(&outcomes);
    println!("{text}");
    if failed > 0 {
        bail!("{failed} of {} displays failed", outcomes.len());
    }
    Ok(())
}

async fn wake(device: &Target) -> Result<Vec<String>> {
    let Some(mac) = device.mac.as_deref() else {
        let name = device.name.as_deref().unwrap_or("<name>");
        bail!("no MAC address saved (add one with `emdx add {name} --manual`)");
    };
    wol::wake(mac, Some(&device.host)).await?;
    Ok(vec![
        format!("✅ Wake-on-LAN sent to {mac}"),
        format!("   {WAKE_LIMITS}"),
    ])
}

/// What Wake-on-LAN can and can't wake, said whenever it is sent on request
pub(crate) const WAKE_LIMITS: &str = "It wakes a display on Wi-Fi in sleep mode. Not one in \
    deep sleep mode, nor one on the wired network, PoE+ or Ethernet dongle (Wake-on-LAN \
    doesn't work there): press their power button.";

/// `emdx change-pin`: on the display, then in the saved settings
async fn change_pin(device: &Target, new_pin: Option<String>) -> Result<()> {
    let new_pin = match new_pin {
        Some(p) => p,
        None => {
            let first = rpassword::prompt_password("New display PIN (6 digits, hidden): ")
                .context("reading the PIN")?;
            settings::check_new_pin(first.trim())?;
            let again =
                rpassword::prompt_password("Enter the PIN again: ").context("reading the PIN")?;
            if first.trim() != again.trim() {
                bail!("the PINs you entered do not match");
            }
            first.trim().to_string()
        }
    };
    let reached = settings::change_pin_on_display(device, &new_pin).await?;
    match &device.name {
        Some(_) => {
            let path = config::default_path()?;
            let name = config::update(&path, |cfg| {
                settings::save_changed_pin(cfg, device, &reached, &new_pin)
            })?;
            println!("✅ The display PIN is changed, and saved for \"{name}\".");
        }
        None => println!("✅ The display PIN is changed: use --display-pin {new_pin} from now on."),
    }
    println!("   Remember it: if you forget it, the display has to be reset.");
    Ok(())
}

/// Sleep now, like the app's "Sleep": only the power command, no setting changed
async fn sleep(device: &Target) -> Result<Vec<String>> {
    let before = Device::new(&device.host, &device.pin).sleep_now().await?;
    Ok(vec![sleep_message(before).into()])
}

/// What waking it takes, from what it said before sleeping
pub(crate) fn sleep_message(before: mdc::BeforeSleep) -> &'static str {
    match before.wake_by() {
        Some(mdc::WakeBy::Network) => {
            "✅ Asleep: `emdx wake` (Wake-on-LAN) or any command wakes it"
        }
        Some(mdc::WakeBy::PowerButton) if before.network_standby == Some(false) => {
            "✅ Asleep, in deep sleep mode (network standby off): press its power button to \
             wake it, the network can't"
        }
        Some(mdc::WakeBy::PowerButton) => {
            "✅ Asleep. It is on the wired network, where Wake-on-LAN doesn't wake it: press \
             its power button to wake it"
        }
        None => "✅ Asleep",
    }
}

async fn content_player(device: &Target, source: Option<PlayerSource>) -> Result<()> {
    use emdx_controller::mdc::content_player::name;
    let mut s = settings::connect(device).await?;
    // Set: say what the display acknowledged. Read right after the change, it can
    // still report the old value for a few seconds.
    let current = match source {
        Some(source) => s
            .set_content_player(source.value())
            .await
            .map(|()| source.value()),
        None => s.content_player().await,
    };
    s.close().await;
    let current = current?;
    let shown = name(current).map_or_else(|| format!("unknown ({current})"), str::to_string);
    println!(
        "{}Content player: {shown}",
        if source.is_some() { "✅ " } else { "" }
    );
    Ok(())
}

async fn discover(timeout: u64) -> Result<()> {
    println!("🔍 Searching for EMDX displays...");
    let waiting = emdx_controller::log::wait_spinner(Some(Duration::from_secs(timeout)));
    let displays = discovery::discover(Duration::from_secs(timeout), |msg| {
        emdx_controller::say!("   {msg}")
    })
    .await?;
    drop(waiting);
    if displays.is_empty() {
        println!("❌ No displays found — sleeping displays do not respond, wake them first");
        return Ok(());
    }
    println!(
        "\n✅ Found {} display{}:",
        displays.len(),
        if displays.len() == 1 { "" } else { "s" }
    );
    // Saved displays the router gave a new address to: follow them by MAC
    let path = config::default_path()?;
    let moved = config::update(&path, |cfg| {
        anyhow::Ok(
            cfg.relocate_by_mac(
                displays
                    .iter()
                    .filter_map(|d| Some((d.mac.as_deref()?, d.host.as_str()))),
            ),
        )
    })?;
    if !moved.is_empty() {
        println!();
        for m in &moved {
            println!(
                "📍 \"{}\" is now at {} (was {}): saved address updated",
                m.name, m.to, m.from
            );
        }
    }
    for d in displays {
        println!("\n  {} ({})", d.name, d.model);
        println!("    Host:   {}", d.host);
        println!("    MAC:    {}", d.mac.as_deref().unwrap_or("unknown"));
        println!("    Serial: {}", d.serial.as_deref().unwrap_or("unknown"));
    }
    Ok(())
}

async fn status(device: &Target) -> Result<Vec<String>> {
    let mut s = settings::connect(device).await?;
    let mut lines = vec![format!(
        "Power:    {}",
        s.power_state().await.unwrap_or("Unknown")
    )];
    lines.push(match s.battery().await {
        Ok(b) => format!(
            "Battery:  {}%{}{}",
            b.level,
            if b.charging { " (charging)" } else { "" },
            if b.healthy { "" } else { " (unhealthy)" }
        ),
        Err(_) => "Battery:  N/A".into(),
    });
    if let Ok(name) = s.device_name().await {
        lines.push(format!("Name:     {name}"));
    }
    if let Ok(serial) = s.serial_number().await {
        lines.push(format!("Serial:   {serial}"));
    }
    if let Ok(version) = s.software_version().await {
        lines.push(format!("Software: {version}"));
    }
    if let Ok(mac) = s.wifi_mac().await {
        lines.push(format!("Wi-Fi MAC: {mac}"));
    }
    if let Some(c) = s.clock().await {
        lines.push(format!(
            "Clock:    {}-{:02}-{:02} {:02}:{:02}",
            c.year, c.month, c.day, c.hour, c.minute
        ));
    }
    if let Ok(done) = s.setup_done().await {
        lines.push(format!(
            "Setup:    {}",
            if done { "completed" } else { "not completed" }
        ));
    }
    if let Ok(t) = s.terms().await {
        let agreed = match t.agreed {
            Some(true) => "accepted",
            Some(false) => "not accepted",
            None => "unknown",
        };
        lines.push(format!("Terms:    {agreed}"));
    }
    if let Ok(v) = s.content_player().await {
        let name =
            mdc::content_player::name(v).map_or_else(|| format!("unknown ({v})"), str::to_string);
        lines.push(format!("Player:   {name}"));
    }
    if let Ok(portrait) = s.portrait().await {
        lines.push(format!(
            "Orientation: {}",
            if portrait { "portrait" } else { "landscape" }
        ));
    }
    if let Ok(colour) = s.background_color().await {
        lines.push(format!(
            "Background colour: {}",
            mdc::bg_color::name(colour).unwrap_or(&format!("unknown ({colour})"))
        ));
    }
    if let Ok(t) = s.sleep_time().await {
        lines.push(format!("Sleep time: {t}"));
    }
    if let Ok(r) = s.daily_refresh().await {
        lines.push(format!(
            "Screen protection time: {}",
            settings::describe_refresh(&r)
        ));
    }
    if let Some(on) = s.network_standby().await {
        lines.push(format!(
            "Network standby: {}",
            if on { "on" } else { "off" }
        ));
    }
    if let Ok(wired) = s.wired().await {
        lines.push(format!(
            "Network: {}",
            if wired { "wired" } else { "Wi-Fi" }
        ));
    }
    // A display without PoE+ refuses the query: then nothing is shown
    if let Ok(on) = s.poe_plus().await {
        lines.push(format!("PoE+: {}", if on { "on" } else { "off" }));
    }
    if let Ok(f) = s.features().await {
        lines.push(format!(
            "Features: low-power Wi-Fi {}, refresh {}",
            if f.low_power_wifi { "yes" } else { "no" },
            if f.refresh_by_refresh {
                "by refresh"
            } else {
                "on new content only"
            }
        ));
    }
    if let Ok(info) = s.contact_info().await {
        for (code, value) in info {
            // Already shown above
            if matches!(code, 0x8001 | 0x8002 | 0x8006) || value.is_empty() {
                continue;
            }
            let label = mdc::contact_info_label(code)
                .map_or_else(|| format!("0x{code:04X}"), str::to_string);
            lines.push(format!("{label}: {value}"));
        }
    }
    s.close().await;
    Ok(lines)
}

async fn show_image(
    device: Target,
    image: &Path,
    local_ip: Option<String>,
    fill: bool,
) -> Result<()> {
    let mut bytes = std::fs::read(image)
        .with_context(|| format!("Image file not found: {}", image.display()))?;
    // JPEG and PNG go as they are; any other format is converted to JPEG first, like
    // slideshows and the web UI (the app re-encodes every image too): an EM32DX drew
    // WebP slowly and never drew a BMP
    let mut ext = match ::image::guess_format(&bytes) {
        Ok(::image::ImageFormat::Jpeg) => "jpg".to_string(),
        Ok(::image::ImageFormat::Png) => "png".to_string(),
        _ if fill => String::new(),
        _ => {
            bytes = read_jpeg(image).await?;
            emdx_controller::say!("🔄 Converted to JPEG (the display shows JPEG and PNG)");
            "jpg".to_string()
        }
    };
    if fill {
        bytes = fill_screen(&device, vec![bytes])
            .await
            .with_context(|| format!("reading the image {}", image.display()))?
            .remove(0);
        ext = "jpg".into();
    }
    println!("Image: {} ({} bytes)", image.display(), bytes.len());
    println!("Display: {}", label(&device));
    push_image(&device, bytes.clone(), &ext, local_ip).await?;
    tell_serve(&device, bytes).await;
    Ok(())
}

/// Tell a running `emdx serve` what was just sent to a saved display, so its page
/// shows it at once (the display's own thumbnail only comes once it has redrawn,
/// which can take a minute or more). Only this computer is contacted, never the
/// display; no server, or any failure, changes nothing.
pub(crate) async fn tell_serve(device: &Target, image: Vec<u8>) {
    let Some(name) = device.name.as_deref() else { return };
    let Ok(config) = config::default_path() else { return };
    let Ok(file) = std::fs::read_to_string(serve::serve_url_file(&config)) else {
        return;
    };
    // Its address, then its key (needed once it has accounts)
    let mut lines = file.lines();
    let (Some(url), key) = (lines.next(), lines.next().unwrap_or_default().trim()) else {
        return;
    };
    let url = format!(
        "{}/api/displays/{}/sent",
        url.trim().trim_end_matches('/'),
        url_path_segment(name)
    );
    let kind = match ::image::guess_format(&image) {
        Ok(::image::ImageFormat::Png) => "image/png",
        _ => "image/jpeg",
    };
    let posted = async {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?
            .post(&url)
            .header("content-type", kind)
            .header(serve::CLI_KEY_HEADER, key)
            .header(serve::REQUESTED_WITH.0, serve::REQUESTED_WITH.1)
            .body(image)
            .send()
            .await?
            .error_for_status()
    }
    .await;
    match posted {
        Ok(_) => tracing::debug!("told emdx serve at {url}"),
        Err(e) => tracing::debug!("couldn't tell emdx serve ({url}): {e}"),
    }
}

/// A display name in a URL path (names are `A-Z a-z 0-9 _ -`, but be safe)
fn url_path_segment(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `emdx slideshow`: read and convert the images, then send them
async fn slideshow(
    device: &Target,
    images: &[PathBuf],
    every: &str,
    name: &str,
    local_ip: Option<String>,
    fill: bool,
) -> Result<()> {
    let interval = content::SlideInterval::parse(every).map_err(anyhow::Error::msg)?;
    let mut jpegs = Vec::new();
    for path in images {
        let jpeg = read_jpeg(path).await?;
        jpegs.push(jpeg);
    }
    if fill {
        jpegs = fill_screen(device, jpegs).await?;
    }
    println!(
        "Slideshow: {} images, each shown for {interval}, on {}",
        jpegs.len(),
        label(device)
    );
    push_slideshow(device, jpegs, interval, name, local_ip).await
}

/// `emdx schedule`: check the entries, read and convert the images, then send them
async fn schedule_cmd(
    device: &Target,
    at: &[String],
    name: &str,
    local_ip: Option<String>,
    fill: bool,
) -> Result<()> {
    // clap gives the values of every `--at` in one list: time, image, time, image…
    let mut planned: Vec<schedule::Entry<PathBuf>> = at
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[time, image]| {
            Ok(schedule::Entry {
                start: content::StartTime::parse(time).map_err(anyhow::Error::msg)?,
                image: PathBuf::from(image),
            })
        })
        .collect::<Result<_>>()?;
    schedule::check(&planned).map_err(anyhow::Error::msg)?;
    planned.sort_by_key(|e| e.start);
    println!("Schedule on {}, every day:", label(device));
    for e in &planned {
        println!("  {}  {}", e.start, e.image.display());
    }
    let mut entries = Vec::new();
    for e in planned {
        entries.push(schedule::Entry {
            start: e.start,
            image: read_jpeg(&e.image).await?,
        });
    }
    if fill {
        let all = vec![true; entries.len()];
        entries = fill_schedule(device, entries, all).await?;
    }
    push_schedule(device, entries, name, local_ip).await
}

/// Read an image file and convert it to the JPEG the display takes
async fn read_jpeg(path: &std::path::Path) -> Result<Vec<u8>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("Image file not found: {}", path.display()))?;
    tokio::task::spawn_blocking(move || {
        emdx_controller::imaging::normalize_jpeg(&bytes, emdx_controller::imaging::QUALITY_DEFAULT)
    })
    .await?
    .with_context(|| format!("reading the image {}", path.display()))
}

/// `--fill`: crop every image to the screen's shape in its current orientation (read from
/// the display, woken first if it can be), so each one fills the whole screen
pub(crate) async fn fill_screen(device: &Target, images: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>> {
    let all = vec![true; images.len()];
    fill_screen_where(device, images, all).await
}

/// [`fill_screen`] for the images whose `fill` is true; the others are left as they are
/// (and the display isn't asked anything when none fills the screen)
pub(crate) async fn fill_screen_where(
    device: &Target,
    images: Vec<Vec<u8>>,
    fill: Vec<bool>,
) -> Result<Vec<Vec<u8>>> {
    if !fill.iter().any(|&f| f) {
        return Ok(images);
    }
    let mut s = settings::connect(device).await?;
    let portrait = s
        .portrait()
        .await
        .context("reading the display's orientation, to fill the screen")?;
    s.close().await;
    let frame = emdx_controller::imaging::screen_frame(portrait);
    tokio::task::spawn_blocking(move || {
        images
            .into_iter()
            .zip(fill)
            .map(|(image, fill)| {
                if fill {
                    emdx_controller::imaging::fill_jpeg(
                        &image,
                        frame,
                        emdx_controller::imaging::QUALITY_DEFAULT,
                    )
                } else {
                    Ok(image)
                }
            })
            .collect()
    })
    .await?
}

/// [`fill_screen_where`] for the images of a schedule: `fill` says which, in order
pub(crate) async fn fill_schedule(
    device: &Target,
    entries: Vec<schedule::Entry>,
    fill: Vec<bool>,
) -> Result<Vec<schedule::Entry>> {
    let (starts, images): (Vec<_>, Vec<_>) =
        entries.into_iter().map(|e| (e.start, e.image)).unzip();
    let images = fill_screen_where(device, images, fill).await?;
    Ok(starts
        .into_iter()
        .zip(images)
        .map(|(start, image)| schedule::Entry { start, image })
        .collect())
}

/// Wake the display if it can be, then send the schedule (see [`schedule::send`])
pub(crate) async fn push_schedule(
    device: &Target,
    entries: Vec<schedule::Entry>,
    name: &str,
    local_ip: Option<String>,
) -> Result<()> {
    // Awake, and at its current address, before working out ours towards it
    let device = &settings::reach(device).await?;
    let local_ip = local_ip.unwrap_or_else(|| local_ip::get_local_ip(Some(&device.host)));
    if local_ip.is_empty() {
        bail!("Could not determine a local IP address; pass --local-ip");
    }
    emdx_controller::say!("🔄 Sending the schedule to {}...", label(device));
    let switched = schedule::send(
        &Device::new(&device.host, &device.pin),
        &local_ip,
        entries,
        name,
    )
    .await?;
    if switched {
        emdx_controller::say!(
            "🖼  Switched the content player to Mobile (needed to show images from emdx)"
        );
    }
    Ok(())
}

/// Wake the display if it can be, then send the slideshow (see [`slideshow::send`])
pub(crate) async fn push_slideshow(
    device: &Target,
    jpegs: Vec<Vec<u8>>,
    interval: content::SlideInterval,
    name: &str,
    local_ip: Option<String>,
) -> Result<()> {
    // Awake, and at its current address, before working out ours towards it
    let device = &settings::reach(device).await?;
    let local_ip = local_ip.unwrap_or_else(|| local_ip::get_local_ip(Some(&device.host)));
    if local_ip.is_empty() {
        bail!("Could not determine a local IP address; pass --local-ip");
    }
    emdx_controller::say!("🔄 Sending the slideshow to {}...", label(device));
    let switched = slideshow::send(
        &Device::new(&device.host, &device.pin),
        &local_ip,
        jpegs,
        interval,
        name,
    )
    .await?;
    if switched {
        emdx_controller::say!(
            "🖼  Switched the content player to Mobile (needed to show images from emdx)"
        );
    }
    Ok(())
}

/// The identification image: `title` in large type, then the display's
/// address, network (a `(label, value)` row: the Wi-Fi network, or wired), MAC,
/// serial and software version, sized to its current orientation.
pub(crate) async fn identification_image(
    device: &Target,
    title: &str,
    network: Option<(&str, String)>,
) -> Result<Vec<u8>> {
    let mut s = settings::connect(device).await?;
    // Not given (only setup knows the Wi-Fi network's name): what the display reports
    let network = match network {
        Some(row) => Some(row),
        None => match s.wired().await {
            Ok(false) => Some(("Network", "Wi-Fi".to_string())),
            Ok(true) if s.poe_plus().await.unwrap_or(false) => {
                Some(("Network", "Wired, PoE+".to_string()))
            }
            Ok(true) => Some(("Network", "Wired".to_string())),
            Err(_) => None,
        },
    };
    let portrait = s.portrait().await.unwrap_or(true);
    let device_name = s.device_name().await.ok();
    let serial = s.serial_number().await.ok();
    let firmware = s.software_version().await.ok();
    let mac = match &device.mac {
        Some(m) => Some(m.clone()),
        None => s.wifi_mac().await.ok(),
    };
    s.close().await;

    let mut rows = vec![("IP address".to_string(), device.host.clone())];
    if let Some((label, value)) = network {
        rows.push((label.to_string(), value));
    }
    for (label, value) in [
        ("MAC address", mac),
        ("Serial number", serial),
        ("Software", firmware),
    ] {
        rows.push((label.to_string(), value.unwrap_or_default()));
    }
    let info = placeholder::Info {
        title: title.to_string(),
        subtitle: device_name.filter(|n| n != title),
        rows,
        footer: None,
    };
    let frame = emdx_controller::imaging::screen_frame(portrait);
    placeholder::render_jpeg(&info, frame)
}

/// Wake the display if it can be, then show `bytes` on it (see [`cms::send_image`])
pub(crate) async fn push_image(
    device: &Target,
    bytes: Vec<u8>,
    ext: &str,
    local_ip: Option<String>,
) -> Result<()> {
    // Awake, and at its current address, before working out ours towards it
    let device = &settings::reach(device).await?;
    let local_ip = local_ip.unwrap_or_else(|| local_ip::get_local_ip(Some(&device.host)));
    if local_ip.is_empty() {
        bail!("Could not determine a local IP address; pass --local-ip");
    }
    emdx_controller::say!("🔄 Sending the image to {}...", label(device));
    let image = cms::Image {
        bytes,
        ext: ext.to_string(),
    };
    let switched = cms::send_image(
        &Device::new(&device.host, &device.pin),
        &local_ip,
        image,
        "emdx image",
    )
    .await?;
    if switched {
        emdx_controller::say!(
            "🖼  Switched the content player to Mobile (needed to show images from emdx)"
        );
    }
    emdx_controller::say!("✅ Image sent");
    Ok(())
}
