//! Saved CLI settings: named displays (`emdx add <name>`) and a default.
//!
//! Stored as JSON in the folder of `--config-dir`, else at `$EMDX_CONFIG`, else `$XDG_CONFIG_HOME/emdx/config.json`
//! (on Windows `%APPDATA%\emdx\config.json`),
//! else `~/.config/emdx/config.json`, readable only by the owner (it holds PINs).
//!
//! ```json
//! { "default": "lobby",
//!   "displays": { "lobby": { "host": "192.168.1.34", "pin": "123456", "mac": "…" } } }
//! ```
//! A file from the single-display version (`{ "host", "pin", "mac" }`) loads
//! as one display named [`LEGACY_NAME`].

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Name given to a display saved before names existed, and the default
/// suggestion for the first display.
pub const LEGACY_NAME: &str = "display";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayEntry {
    pub host: String,
    pub pin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// Bluetooth address, saved by `emdx setup`: a later setup of the same display
    /// recognizes it (before it is on the network) and keeps its name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth: Option<String>,
}

/// A saved display found at a new address (see [`CliConfig::relocate_by_mac`])
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Relocated {
    pub name: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub displays: BTreeMap<String, DisplayEntry>,
}

/// Display names: 1–32 of `A-Z a-z 0-9 _ -`.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        bail!("invalid display name {name:?}: use 1-32 letters, digits, '-' or '_'");
    }
    Ok(())
}

impl CliConfig {
    /// Every saved display as a command target, in name order (for `--all`).
    pub fn targets(&self) -> Vec<Target> {
        self.displays
            .iter()
            .map(|(name, d)| Target {
                name: Some(name.clone()),
                host: d.host.clone(),
                pin: d.pin.clone(),
                mac: d.mac.clone().filter(|m| !m.is_empty()),
            })
            .collect()
    }

    pub fn names(&self) -> Vec<&str> {
        self.displays.keys().map(String::as_str).collect()
    }

    fn names_hint(&self) -> String {
        if self.displays.is_empty() {
            "none saved".into()
        } else {
            format!("saved: {}", self.names().join(", "))
        }
    }

    /// The display used when none is named: the explicit default, or the
    /// only saved display.
    pub fn default_name(&self) -> Option<&str> {
        match &self.default {
            Some(d) if self.displays.contains_key(d) => Some(d),
            _ if self.displays.len() == 1 => self.displays.keys().next().map(String::as_str),
            _ => None,
        }
    }

    pub fn get(&self, name: &str) -> Result<&DisplayEntry> {
        self.displays
            .get(name)
            .with_context(|| format!("unknown display {name:?} ({})", self.names_hint()))
    }

    /// Add or replace a display. The first display becomes the default. A Bluetooth
    /// address saved for it is kept when the new entry has none, unless the MAC changed
    /// (another panel under that name: the address belongs to the old one).
    pub fn upsert(&mut self, name: &str, mut entry: DisplayEntry, make_default: bool) -> Result<()> {
        validate_name(name)?;
        if entry.bluetooth.is_none() {
            let norm = |m: &Option<String>| {
                m.as_deref()
                    .filter(|m| !m.is_empty())
                    .map(emdx_controller::discovery::normalize_mac)
            };
            entry.bluetooth = self
                .displays
                .get(name)
                .filter(|old| {
                    let (old_mac, new_mac) = (norm(&old.mac), norm(&entry.mac));
                    old_mac.is_none() || new_mac.is_none() || old_mac == new_mac
                })
                .and_then(|old| old.bluetooth.clone());
        }
        self.displays.insert(name.to_string(), entry);
        if make_default || self.default_name().is_none() || self.displays.len() == 1 {
            self.default = Some(name.to_string());
        }
        Ok(())
    }

    /// The name a display is saved under, recognized by its Bluetooth address
    #[cfg_attr(not(feature = "ble"), allow(dead_code))] // only the Bluetooth setup
    pub fn name_by_bluetooth(&self, address: &str) -> Option<&str> {
        self.displays
            .iter()
            .find(|(_, e)| {
                e.bluetooth
                    .as_deref()
                    .is_some_and(|b| b.eq_ignore_ascii_case(address))
            })
            .map(|(n, _)| n.as_str())
    }

    /// The other names this same display is saved under: same MAC or same Bluetooth
    /// address as `entry`
    #[cfg_attr(not(feature = "ble"), allow(dead_code))] // only the Bluetooth setup
    pub fn same_display(&self, entry: &DisplayEntry, except: &str) -> Vec<String> {
        let norm = emdx_controller::discovery::normalize_mac;
        let mac = entry.mac.as_deref().filter(|m| !m.is_empty()).map(norm);
        self.displays
            .iter()
            .filter(|(n, _)| n.as_str() != except)
            .filter(|(_, e)| {
                let same_mac = mac.is_some()
                    && e.mac.as_deref().filter(|m| !m.is_empty()).map(norm) == mac;
                let same_bt = matches!(
                    (&entry.bluetooth, &e.bluetooth),
                    (Some(a), Some(b)) if a.eq_ignore_ascii_case(b)
                );
                same_mac || same_bt
            })
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Save a display that was just set up under `name`, replacing any other entry
    /// for the same display (same MAC or Bluetooth address) so it isn't saved twice.
    /// The default moves to it when it was one of those, or when it is the first.
    /// Returns the names it replaced.
    #[cfg_attr(not(feature = "ble"), allow(dead_code))] // only the Bluetooth setup
    pub fn save_set_up(&mut self, name: &str, entry: DisplayEntry) -> Result<Vec<String>> {
        validate_name(name)?;
        let replaced = self.same_display(&entry, name);
        let was_default = replaced.iter().any(|n| self.default.as_deref() == Some(n));
        for old in &replaced {
            self.displays.remove(old);
        }
        let first = self.displays.is_empty();
        self.upsert(name, entry, first || was_default)?;
        Ok(replaced)
    }

    pub fn set_default(&mut self, name: &str) -> Result<()> {
        self.get(name)?;
        self.default = Some(name.to_string());
        Ok(())
    }

    /// Remove a display; if it was the default, the first remaining one takes over.
    pub fn remove(&mut self, name: &str) -> Result<DisplayEntry> {
        let removed = self
            .displays
            .remove(name)
            .with_context(|| format!("unknown display {name:?} ({})", self.names_hint()))?;
        if self.default.as_deref() == Some(name) {
            self.default = self.displays.keys().next().cloned();
        }
        Ok(removed)
    }

    /// Displays found on the network (`(mac, host)` pairs) whose MAC matches a saved
    /// display at another address: that display was given a new IP by the router, so
    /// its address is updated. A MAC saved for more than one display is left alone.
    /// Returns what moved, in name order.
    pub fn relocate_by_mac<'a>(
        &mut self,
        found: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Vec<Relocated> {
        let found: Vec<(String, &str)> = found
            .into_iter()
            .map(|(mac, host)| (emdx_controller::discovery::normalize_mac(mac), host))
            .collect();
        let mut moved = Vec::new();
        let saved_macs: Vec<String> = self
            .displays
            .values()
            .filter_map(|e| e.mac.as_deref())
            .map(emdx_controller::discovery::normalize_mac)
            .collect();
        for (name, entry) in &mut self.displays {
            let Some(mac) = entry
                .mac
                .as_deref()
                .map(emdx_controller::discovery::normalize_mac)
            else {
                continue;
            };
            if saved_macs.iter().filter(|m| **m == mac).count() > 1 {
                continue;
            }
            let mut hosts = found.iter().filter(|(m, _)| *m == mac).map(|(_, h)| *h);
            let (Some(host), None) = (hosts.next(), hosts.next()) else {
                continue;
            };
            if host != entry.host {
                moved.push(Relocated {
                    name: name.clone(),
                    from: std::mem::replace(&mut entry.host, host.to_string()),
                    to: host.to_string(),
                });
            }
        }
        moved
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        validate_name(to)?;
        if self.displays.contains_key(to) {
            bail!("a display named {to:?} already exists");
        }
        let entry = self.remove_keep_default(from)?;
        self.displays.insert(to.to_string(), entry);
        if self.default.as_deref() == Some(from) {
            self.default = Some(to.to_string());
        }
        Ok(())
    }

    fn remove_keep_default(&mut self, name: &str) -> Result<DisplayEntry> {
        self.displays
            .remove(name)
            .with_context(|| format!("unknown display {name:?} ({})", self.names_hint()))
    }

    /// Parse the current format, or the single-display format it replaced.
    pub fn from_json(value: Value) -> Result<CliConfig> {
        if value.get("displays").is_some() {
            let config: CliConfig = serde_json::from_value(value)?;
            for name in config.displays.keys() {
                validate_name(name)?;
            }
            return Ok(config);
        }
        if value.get("host").is_some() {
            let entry: DisplayEntry = serde_json::from_value(value)?;
            let mut config = CliConfig::default();
            config.upsert(LEGACY_NAME, entry, true)?;
            return Ok(config);
        }
        bail!("unrecognized settings format")
    }
}

/// Config file location from the relevant environment values.
pub fn path_from(
    emdx_config: Option<&str>,
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    let non_empty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(p) = non_empty(emdx_config) {
        return Some(p);
    }
    if let Some(xdg) = non_empty(xdg_config_home) {
        return Some(xdg.join("emdx").join("config.json"));
    }
    non_empty(home).map(|h| h.join(".config").join("emdx").join("config.json"))
}

/// The settings file in the folder of `--config-dir`, when given ([`use_dir`])
static IN_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Keep the settings, and all that goes next to them, in `dir` (`--config-dir`), over
/// the environment. Called once, at start-up; `dir` is created when first written to.
pub fn use_dir(dir: &Path) -> Result<()> {
    let _ = IN_DIR.set(path_in(dir)?);
    Ok(())
}

fn path_in(dir: &Path) -> Result<PathBuf> {
    let dir = std::path::absolute(dir)
        .with_context(|| format!("invalid config folder {:?}", dir.display().to_string()))?;
    if dir.exists() && !dir.is_dir() {
        bail!("--config-dir takes a folder, and {} is a file", dir.display());
    }
    Ok(dir.join("config.json"))
}

/// Where the settings file is: `--config-dir`, else the environment
pub fn default_path() -> Result<PathBuf> {
    match IN_DIR.get() {
        Some(path) => Ok(path.clone()),
        None => path_from_env(),
    }
}

#[cfg(not(windows))]
fn path_from_env() -> Result<PathBuf> {
    let var = |k: &str| std::env::var(k).ok();
    path_from(
        var("EMDX_CONFIG").as_deref(),
        var("XDG_CONFIG_HOME").as_deref(),
        var("HOME").as_deref(),
    )
    .context("cannot locate a config folder: pass --config-dir, or set EMDX_CONFIG or HOME")
}

/// `%APPDATA%\emdx\config.json` (APPDATA is Windows' XDG_CONFIG_HOME: the user's
/// roaming settings, private to them), unless EMDX_CONFIG says otherwise
#[cfg(windows)]
fn path_from_env() -> Result<PathBuf> {
    let var = |k: &str| std::env::var(k).ok();
    path_from(
        var("EMDX_CONFIG").as_deref(),
        var("APPDATA").as_deref(),
        None,
    )
    .context("cannot locate a config folder: pass --config-dir, or set EMDX_CONFIG or APPDATA")
}

/// An empty config when nothing has been saved yet.
pub fn load(path: &Path) -> Result<CliConfig> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(anyhow::Error::from)
            .and_then(CliConfig::from_json)
            .with_context(|| format!("invalid config file {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CliConfig::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write atomically with owner-only permissions.
/// Held while the settings file is read, changed and written back ([`update`]), so
/// two changes at once (two requests in `emdx serve`) can't lose one another.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Load, change and save the settings in one go: nothing else in this process
/// changes them in between. `change` returning an error saves nothing.
pub fn update<T, E: From<anyhow::Error>>(
    path: &Path,
    change: impl FnOnce(&mut CliConfig) -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut config = load(path)?;
    let out = change(&mut config)?;
    write(path, &config)?;
    Ok(out)
}

/// Save the whole settings file (prefer [`update`] to change it).
pub fn save(path: &Path, config: &CliConfig) -> Result<()> {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    write(path, config)
}

fn write(path: &Path, config: &CliConfig) -> Result<()> {
    write_private(path, &serde_json::to_vec_pretty(config)?)
}

/// Write `body` to `path` atomically (a temporary file, then renamed), readable by
/// the owner only: the settings, the web accounts and the history hold secrets or
/// who did what.
pub(crate) fn write_private(path: &Path, body: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // A name of its own: two writers never share (and truncate) one temporary file
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(body)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Connection details for a command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    /// Saved display this came from, if any
    pub name: Option<String>,
    pub host: String,
    pub pin: String,
    pub mac: Option<String>,
}

/// Pick the saved display (`--display`, else the default), then let explicit
/// flags override its fields. Flags alone (host + pin) need no saved display.
pub fn resolve(
    display: Option<&str>,
    host: Option<String>,
    pin: Option<String>,
    mac: Option<String>,
    saved: &CliConfig,
) -> Result<Target> {
    let named = match display {
        Some(name) => Some((name, saved.get(name)?)),
        None if host.is_some() && pin.is_some() => None,
        None => match saved.default_name() {
            Some(name) => Some((name, saved.get(name)?)),
            None if saved.displays.len() > 1 => bail!(
                "several displays are saved ({}); pick one with --display <name> \
                 or set a default with `emdx displays default <name>`",
                saved.names().join(", ")
            ),
            None => None,
        },
    };
    let entry = named.map(|(_, e)| e);
    let non_empty = |v: Option<String>| v.filter(|s| !s.is_empty());
    let host = non_empty(host.or_else(|| entry.map(|e| e.host.clone())));
    let pin = non_empty(pin.or_else(|| entry.map(|e| e.pin.clone())));
    let mac = non_empty(mac.or_else(|| entry.and_then(|e| e.mac.clone())));
    match (host, pin) {
        (Some(host), Some(pin)) => Ok(Target {
            name: named.map(|(n, _)| n.to_string()),
            host,
            pin,
            mac,
        }),
        (host, _) => bail!(
            "no display configured: run `emdx add` (or `emdx setup` for a new display) or pass {}",
            if host.is_none() {
                "--host and --display-pin"
            } else {
                "--display-pin"
            }
        ),
    }
}

/// MAC for `wake`: flag, else the selected/default saved display.
pub fn resolve_mac(
    display: Option<&str>,
    mac: Option<String>,
    saved: &CliConfig,
) -> Result<String> {
    if let Some(mac) = mac.filter(|s| !s.is_empty()) {
        return Ok(mac);
    }
    let name = match display {
        Some(name) => name,
        None => saved
            .default_name()
            .context("no MAC address configured: run `emdx add` or pass --mac")?,
    };
    saved
        .get(name)?
        .mac
        .clone()
        .filter(|s| !s.is_empty())
        .with_context(|| {
            format!("display {name:?} has no MAC address: run `emdx add {name}` or pass --mac")
        })
}

/// Whether a saved display address (an IP, or a name) is this IP.
pub fn host_is(host: &str, ip: std::net::IpAddr) -> bool {
    use std::net::ToSocketAddrs;
    match host.trim().parse::<std::net::IpAddr>() {
        Ok(h) => h.to_canonical() == ip.to_canonical(),
        Err(_) => (host.trim(), 0)
            .to_socket_addrs()
            .is_ok_and(|mut addrs| addrs.any(|a| a.ip().to_canonical() == ip.to_canonical())),
    }
}

/// A display PIN as the display takes it: exactly 6 digits.
pub fn validate_pin(pin: &str) -> Result<()> {
    if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
        bail!("the display PIN must be 6 digits");
    }
    Ok(())
}

/// `123456` → `1****6`, for display. By character, so even a PIN saved before
/// validation existed (any text) can't make it fail.
pub fn mask_pin(pin: &str) -> String {
    let chars: Vec<char> = pin.chars().collect();
    match chars.len() {
        0 => String::new(),
        n @ 1..=2 => "*".repeat(n),
        n => format!("{}{}{}", chars[0], "*".repeat(n - 2), chars[n - 1]),
    }
}

/// Parse a 1-based menu choice.
pub fn parse_choice(input: &str, count: usize) -> Option<usize> {
    input
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=count).contains(n))
        .map(|n| n - 1)
}

/// Turn a display's own name ("Samsung EMDX 743D") into a valid saved name.
pub fn suggest_name(friendly: &str) -> String {
    let mut out = String::new();
    for c in friendly.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_end_matches('-').chars().take(29).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        LEGACY_NAME.into()
    } else {
        out
    }
}

/// `base`, or `base-2`, `base-3`… when already taken.
pub fn unique_name(base: &str, saved: &CliConfig) -> String {
    if !saved.displays.contains_key(base) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !saved.displays.contains_key(candidate))
        .expect("an unused suffix exists")
}

#[cfg(test)]
mod pin_tests {
    use super::*;

    #[test]
    fn masks_any_pin_without_failing() {
        assert_eq!(mask_pin("123456"), "1****6");
        assert_eq!(mask_pin(""), "");
        assert_eq!(mask_pin("é"), "*");
        // Multi-byte characters at both ends (this used to slice inside one)
        assert_eq!(mask_pin("éaé"), "é*é");
        assert_eq!(mask_pin("日本語の"), "日**の");
    }

    #[test]
    fn changes_made_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let threads: Vec<_> = (0..20)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    update(&path, |cfg| {
                        cfg.upsert(
                            &format!("d{i}"),
                            DisplayEntry {
                                host: format!("192.0.2.{i}"),
                                pin: "123456".into(),
                                mac: None,
                                bluetooth: None,
                            },
                            false,
                        )
                    })
                    .unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(load(&path).unwrap().displays.len(), 20, "no change lost");
        // No temporary file left behind
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn a_display_pin_is_six_ascii_digits() {
        for bad in ["", "12345", "1234567", "12345a", "éa", "１２３４５６"] {
            assert!(validate_pin(bad).is_err(), "{bad:?}");
        }
        validate_pin("654321").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Set up again (here, an earlier entry without its Bluetooth address): replaced,
    /// not saved twice, and still the default
    #[test]
    fn a_display_set_up_again_replaces_its_old_entry() {
        let mut cfg = CliConfig::default();
        cfg.upsert("lobby", entry("192.168.0.72", Some("84:E5:D8:E3:A6:01")), true)
            .unwrap();
        cfg.upsert("hall", entry("192.168.0.80", Some("84:E5:D8:E3:A6:02")), false)
            .unwrap();
        let mut again = entry("192.168.0.73", Some("84-e5-d8-e3-a6-01"));
        again.bluetooth = Some("B0:F2:F6:55:0D:0C".into());
        assert_eq!(cfg.same_display(&again, "lobby-2"), ["lobby"]);
        assert_eq!(cfg.save_set_up("lobby-2", again).unwrap(), ["lobby"]);
        assert_eq!(cfg.names(), ["hall", "lobby-2"]);
        assert_eq!(cfg.default_name(), Some("lobby-2"));
        // Next time it is recognized before it is on the network
        assert_eq!(cfg.name_by_bluetooth("b0:f2:f6:55:0d:0c"), Some("lobby-2"));
        // And editing it elsewhere (no Bluetooth address given, same MAC however
        // written) keeps that address
        cfg.upsert("lobby-2", entry("192.168.0.74", Some("84-e5-d8-e3-a6-1")), false)
            .unwrap();
        assert_eq!(cfg.name_by_bluetooth("B0:F2:F6:55:0D:0C"), Some("lobby-2"));
        // Another panel saved under that name (another MAC): the address isn't its own
        let mut swapped = cfg.clone();
        swapped
            .upsert("lobby-2", entry("192.168.0.74", Some("84:E5:D8:E3:A6:99")), false)
            .unwrap();
        assert_eq!(swapped.name_by_bluetooth("B0:F2:F6:55:0D:0C"), None);
        // Saved under its own name: nothing else replaced
        let same = cfg.displays["lobby-2"].clone();
        assert!(cfg.save_set_up("lobby-2", same).unwrap().is_empty());
        assert_eq!(cfg.names(), ["hall", "lobby-2"]);
    }

    fn entry(host: &str, mac: Option<&str>) -> DisplayEntry {
        DisplayEntry {
            host: host.into(),
            pin: "123456".into(),
            mac: mac.map(Into::into),
            bluetooth: None,
        }
    }

    #[test]
    fn relocates_displays_by_mac() {
        let mut c = two();
        // Same MAC in another notation, new address; unknown MACs are ignored
        let moved = c.relocate_by_mac([
            ("AA-AA-AA-AA-AA-AA", "10.0.0.9"),
            ("bb:bb:bb:bb:bb:bb", "10.0.0.2"),
        ]);
        assert_eq!(
            moved,
            vec![Relocated {
                name: "lobby".into(),
                from: "10.0.0.1".into(),
                to: "10.0.0.9".into()
            }]
        );
        assert_eq!(c.displays["lobby"].host, "10.0.0.9");
        assert_eq!(c.displays["office"].host, "10.0.0.2");
        // Already at that address: nothing to do
        assert!(c
            .relocate_by_mac([("aa:aa:aa:aa:aa:aa", "10.0.0.9")])
            .is_empty());
        // Ambiguous: the MAC answers from two addresses
        assert!(c
            .relocate_by_mac([
                ("aa:aa:aa:aa:aa:aa", "10.0.0.3"),
                ("aa:aa:aa:aa:aa:aa", "10.0.0.4")
            ])
            .is_empty());
        // Ambiguous: two saved displays share the MAC
        c.upsert("copy", entry("10.0.0.5", Some("aa:aa:aa:aa:aa:aa")), false)
            .unwrap();
        assert!(c
            .relocate_by_mac([("aa:aa:aa:aa:aa:aa", "10.0.0.6")])
            .is_empty());
    }

    fn two() -> CliConfig {
        let mut c = CliConfig::default();
        c.upsert("lobby", entry("10.0.0.1", Some("aa:aa:aa:aa:aa:aa")), false)
            .unwrap();
        c.upsert("office", entry("10.0.0.2", None), false).unwrap();
        c
    }

    #[test]
    fn config_dir_holds_the_settings_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(path_in(tmp.path()).unwrap(), tmp.path().join("config.json"));
        // Not there yet: created when first saved to
        let new = tmp.path().join("a").join("b");
        let path = path_in(&new).unwrap();
        save(&path, &CliConfig::default()).unwrap();
        assert!(new.join("config.json").is_file());
        // Relative to the current folder
        assert!(path_in(Path::new("here")).unwrap().is_absolute());
        // The file instead of its folder, or nothing
        assert!(path_in(&path).is_err());
        assert!(path_in(Path::new("")).is_err());
    }

    #[test]
    fn path_precedence() {
        assert_eq!(
            path_from(Some("/x/c.json"), Some("/xdg"), Some("/home/u")),
            Some("/x/c.json".into())
        );
        assert_eq!(
            path_from(None, Some("/xdg"), Some("/home/u")),
            Some("/xdg/emdx/config.json".into())
        );
        assert_eq!(
            path_from(Some(""), Some(""), Some("/home/u")),
            Some("/home/u/.config/emdx/config.json".into())
        );
        assert_eq!(path_from(None, None, None), None);
    }

    #[test]
    fn names_are_validated() {
        for ok in ["lobby", "Office_2", "a", "x-y"] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "has space", "../etc", "é", &"x".repeat(33)] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn first_display_becomes_default() {
        let c = two();
        assert_eq!(c.default.as_deref(), Some("lobby"));
        assert_eq!(c.default_name(), Some("lobby"));
        assert_eq!(c.names(), ["lobby", "office"]);
    }

    #[test]
    fn upsert_with_default_flag_and_replace() {
        let mut c = two();
        c.upsert("office", entry("10.0.0.9", None), true).unwrap();
        assert_eq!(c.default_name(), Some("office"));
        assert_eq!(c.get("office").unwrap().host, "10.0.0.9");
        assert!(c.upsert("bad name", entry("h", None), false).is_err());
    }

    #[test]
    fn removing_the_default_hands_it_over() {
        let mut c = two();
        c.remove("lobby").unwrap();
        assert_eq!(c.default.as_deref(), Some("office"));
        c.remove("office").unwrap();
        assert_eq!(c.default, None);
        assert!(c
            .remove("office")
            .unwrap_err()
            .to_string()
            .contains("none saved"));
    }

    #[test]
    fn rename_keeps_default() {
        let mut c = two();
        c.rename("lobby", "hall").unwrap();
        assert_eq!(c.default.as_deref(), Some("hall"));
        assert_eq!(c.get("hall").unwrap().host, "10.0.0.1");
        assert!(c.rename("hall", "office").is_err(), "target exists");
        assert!(c.rename("nope", "x").is_err());
    }

    #[test]
    fn set_default_requires_known_name() {
        let mut c = two();
        c.set_default("office").unwrap();
        assert_eq!(c.default_name(), Some("office"));
        let err = c.set_default("garage").unwrap_err().to_string();
        assert!(err.contains("saved: lobby, office"), "{err}");
    }

    #[test]
    fn loads_legacy_single_display_file() {
        let c = CliConfig::from_json(json!({ "host": "192.168.1.34", "pin": "1", "mac": "m" }))
            .unwrap();
        assert_eq!(c.default_name(), Some(LEGACY_NAME));
        assert_eq!(c.get(LEGACY_NAME).unwrap().host, "192.168.1.34");
        assert!(CliConfig::from_json(json!({ "nonsense": true })).is_err());
        assert!(CliConfig::from_json(
            json!({ "displays": { "bad name": { "host": "h", "pin": "p" } } })
        )
        .is_err());
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        assert_eq!(load(&path).unwrap(), CliConfig::default());
        save(&path, &two()).unwrap();
        assert_eq!(load(&path).unwrap(), two());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"default\": \"lobby\""), "{text}");
    }

    #[test]
    fn upgrades_legacy_file_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"host":"h","pin":"p"}"#).unwrap();
        let c = load(&path).unwrap();
        save(&path, &c).unwrap();
        assert_eq!(load(&path).unwrap().get(LEGACY_NAME).unwrap().host, "h");
        assert!(fs::read_to_string(&path).unwrap().contains("\"displays\""));
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        save(&path, &two()).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn invalid_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "not json").unwrap();
        assert!(load(&path)
            .unwrap_err()
            .to_string()
            .contains("invalid config file"));
    }

    #[test]
    fn resolve_uses_default_or_named_display() {
        let c = two();
        let t = resolve(None, None, None, None, &c).unwrap();
        assert_eq!(
            (t.name.as_deref(), t.host.as_str()),
            (Some("lobby"), "10.0.0.1")
        );
        let t = resolve(Some("office"), None, None, None, &c).unwrap();
        assert_eq!(
            (t.name.as_deref(), t.host.as_str(), t.mac),
            (Some("office"), "10.0.0.2", None)
        );
        let err = resolve(Some("garage"), None, None, None, &c)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown display \"garage\""), "{err}");
    }

    #[test]
    fn resolve_flags_override_fields() {
        let c = two();
        let t = resolve(
            Some("lobby"),
            Some("10.9.9.9".into()),
            None,
            Some("bb:bb:bb:bb:bb:bb".into()),
            &c,
        )
        .unwrap();
        assert_eq!(
            (t.host.as_str(), t.pin.as_str(), t.mac.as_deref()),
            ("10.9.9.9", "123456", Some("bb:bb:bb:bb:bb:bb"))
        );
        // host + pin alone don't touch saved displays
        let t = resolve(None, Some("h".into()), Some("p".into()), None, &c).unwrap();
        assert_eq!((t.name, t.mac), (None, None));
    }

    #[test]
    fn resolve_without_default_asks_to_choose() {
        let mut c = two();
        c.default = Some("gone".into());
        let err = resolve(None, None, None, None, &c).unwrap_err().to_string();
        assert!(
            err.contains("several displays are saved (lobby, office)"),
            "{err}"
        );
        let err = resolve(None, None, None, None, &CliConfig::default())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("emdx add") && err.contains("--host and --display-pin"),
            "{err}"
        );
        let err = resolve(None, Some("h".into()), None, None, &CliConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.ends_with("pass --display-pin"), "{err}");
    }

    #[test]
    fn wake_mac_resolution() {
        let c = two();
        assert_eq!(resolve_mac(None, None, &c).unwrap(), "aa:aa:aa:aa:aa:aa");
        assert_eq!(
            resolve_mac(Some("office"), Some("x".into()), &c).unwrap(),
            "x"
        );
        let err = resolve_mac(Some("office"), None, &c)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"office\" has no MAC"), "{err}");
        assert!(resolve_mac(None, None, &CliConfig::default()).is_err());
    }

    #[test]
    fn pin_masking() {
        assert_eq!(mask_pin("123456"), "1****6");
        assert_eq!(mask_pin("12"), "**");
        assert_eq!(mask_pin(""), "");
    }

    #[test]
    fn menu_choices() {
        assert_eq!(parse_choice(" 2 ", 3), Some(1));
        assert_eq!(parse_choice("0", 3), None);
        assert_eq!(parse_choice("4", 3), None);
        assert_eq!(parse_choice("x", 3), None);
    }

    #[test]
    fn name_suggestions() {
        assert_eq!(suggest_name("Samsung EMDX 743D"), "samsung-emdx-743d");
        assert_eq!(suggest_name("  Lobby / North  "), "lobby-north");
        assert_eq!(suggest_name("***"), LEGACY_NAME);
        assert!(validate_name(&suggest_name(&"long name ".repeat(10))).is_ok());
        let c = two();
        assert_eq!(unique_name("hall", &c), "hall");
        assert_eq!(unique_name("lobby", &c), "lobby-2");
        let mut c = c;
        c.upsert("lobby-2", entry("h", None), false).unwrap();
        assert_eq!(unique_name("lobby", &c), "lobby-3");
        assert!(validate_name(&unique_name(&suggest_name(&"x".repeat(40)), &c)).is_ok());
    }

    #[test]
    fn targets_cover_every_display() {
        let targets = two().targets();
        let summary: Vec<_> = targets
            .iter()
            .map(|t| {
                (
                    t.name.as_deref().unwrap(),
                    t.host.as_str(),
                    t.mac.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("lobby", "10.0.0.1", Some("aa:aa:aa:aa:aa:aa")),
                ("office", "10.0.0.2", None)
            ]
        );
        assert!(CliConfig::default().targets().is_empty());
    }
}
