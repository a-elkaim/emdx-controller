//! Who did what through the web interface (`emdx serve`): every change made there
//! (sends, settings, setup, resets, accounts logging in and out…), with the user, the
//! display, what was asked and whether it worked. The command line keeps none.
//!
//! One JSON object per line in `history.jsonl` next to the saved displays, readable
//! by the owner only. PINs and passwords are never written: the fields that hold
//! them are left out. Entries are kept [`WebSettings::history_days`] days (two weeks
//! unless an admin changes it), checked at most once an hour. Past [`MAX_BYTES`] the
//! file is also renamed `history.jsonl.1` (replacing the previous one) and a new one
//! started.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Size at which the file is rotated
const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Writes are one at a time: lines never interleave
static WRITING: Mutex<()> = Mutex::new(());

/// Old entries are looked for at most this often
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

/// The web interface's own settings, changed from its admin panel (`web.json`, next
/// to the saved displays)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebSettings {
    /// How many days of history are kept
    #[serde(default = "default_days")]
    pub history_days: u32,
}

/// Two weeks
pub(crate) const DEFAULT_DAYS: u32 = 14;
pub(crate) const MAX_DAYS: u32 = 365;

fn default_days() -> u32 {
    DEFAULT_DAYS
}

impl Default for WebSettings {
    fn default() -> Self {
        WebSettings {
            history_days: DEFAULT_DAYS,
        }
    }
}

impl WebSettings {
    pub(crate) fn path(config_path: &Path) -> PathBuf {
        config_path.with_file_name("web.json")
    }

    /// No file yet: the defaults
    pub(crate) fn load(path: &Path) -> Result<WebSettings> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid settings file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WebSettings::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        if !(1..=MAX_DAYS).contains(&self.history_days) {
            anyhow::bail!("the history is kept 1 to {MAX_DAYS} days");
        }
        crate::config::write_private(path, &serde_json::to_vec_pretty(self)?)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    /// Local time, RFC 3339
    pub at: String,
    /// The account, or `None` while the web interface has no accounts
    pub user: Option<String>,
    pub display: Option<String>,
    /// What was done, in words ("Sent an image")
    pub action: String,
    /// What was asked, without PINs or passwords
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub ok: bool,
    /// Why it failed, when it did
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Longest kept: a name or a display, what was done, why it failed, and what was
/// asked (as JSON). Longer is cut: a request can't fill the history.
const MAX_NAME: usize = 64;
const MAX_ACTION: usize = 200;
const MAX_ERROR: usize = 500;
const MAX_DETAILS: usize = 4096;

fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

impl Entry {
    /// The entry as written: every field within its limit
    fn bounded(&self) -> Entry {
        let details = self.details.as_ref().map(|d| {
            if d.to_string().len() <= MAX_DETAILS {
                d.clone()
            } else {
                serde_json::json!({ "truncated": true })
            }
        });
        Entry {
            at: self.at.clone(),
            user: self.user.as_deref().map(|u| cut(u, MAX_NAME)),
            display: self.display.as_deref().map(|d| cut(d, MAX_NAME)),
            action: cut(&self.action, MAX_ACTION),
            details,
            ok: self.ok,
            error: self.error.as_deref().map(|e| cut(e, MAX_ERROR)),
        }
    }

    pub(crate) fn new(user: Option<&str>, display: Option<&str>, action: &str) -> Entry {
        Entry {
            at: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            user: user.map(str::to_string),
            display: display.map(str::to_string),
            action: action.to_string(),
            details: None,
            ok: true,
            error: None,
        }
    }
}

/// `history.jsonl`, next to the saved displays
pub(crate) fn path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("history.jsonl")
}

/// Append one entry (owner-only file); entries older than `keep_days` go, looked
/// for at most once an hour
pub(crate) fn record(path: &Path, entry: &Entry, keep_days: u32) -> Result<()> {
    let _one = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        std::fs::rename(path, path.with_extension("jsonl.1"))
            .with_context(|| format!("rotating {}", path.display()))?;
    }
    static LAST_PRUNE: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    {
        let mut last = LAST_PRUNE.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            *last = Some(std::time::Instant::now());
            // Old entries left for the next time: never a reason to lose this one
            if let Err(e) = prune(path, keep_days, chrono::Local::now()) {
                emdx_controller::say_err!("⚠️  Couldn't remove old history entries: {e:#}");
            }
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let mut line = serde_json::to_vec(&entry.bounded())?;
    line.push(b'\n');
    file.write_all(&line)
        .with_context(|| format!("writing {}", path.display()))
}

/// Remove the entries older than `keep_days` before `now`, from both files. Call with
/// [`WRITING`] held.
fn prune(path: &Path, keep_days: u32, now: chrono::DateTime<chrono::Local>) -> Result<()> {
    let oldest = now - chrono::Duration::days(i64::from(keep_days.max(1)));
    // Only what is known to be too old goes (a line that can't be read stays: reading
    // skips it anyway, and the size limit gets rid of it in time)
    let recent = |line: &&str| {
        serde_json::from_str::<Entry>(line)
            .ok()
            .and_then(|e| chrono::DateTime::parse_from_rfc3339(&e.at).ok())
            .is_none_or(|at| at >= oldest)
    };
    for file in [path.with_extension("jsonl.1"), path.to_path_buf()] {
        let text = match std::fs::read(&file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
        let kept: Vec<&str> = text.lines().filter(recent).collect();
        if kept.len() == text.lines().count() {
            continue;
        }
        if kept.is_empty() && file != path {
            std::fs::remove_file(&file)?;
            continue;
        }
        let mut body = kept.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        crate::config::write_private(&file, body.as_bytes())?;
    }
    Ok(())
}

/// The newest entries first, at most `limit`, only for `display` when given (the
/// rotated file is read too when the current one has too few)
pub(crate) fn read(path: &Path, display: Option<&str>, limit: usize) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for file in [path.to_path_buf(), path.with_extension("jsonl.1")] {
        // A line torn by a crash may not even be text: skipped like any damaged one
        let text = match std::fs::read(&file) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
        for line in text.lines().rev() {
            // A damaged line (a crash mid-write) is skipped, not fatal
            let Ok(entry) = serde_json::from_str::<Entry>(line) else {
                continue;
            };
            if display.is_some_and(|d| entry.display.as_deref() != Some(d)) {
                continue;
            }
            out.push(entry);
            if out.len() >= limit {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

/// What was asked, safe to keep: every field whose name holds `pin` or `password`
/// (any case, at any depth) is left out
pub(crate) fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| {
                    let k = k.to_ascii_lowercase();
                    !k.contains("pin") && !k.contains("password")
                })
                .map(|(k, v)| (k.clone(), redact(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

/// What a web request does, in words, from its method and path; `None` for those
/// that change nothing (reads) or are recorded where they happen (login, logout,
/// setups, which report their outcome later)
pub(crate) fn action_of(method: &str, path: &str) -> Option<&'static str> {
    let rest = path.strip_prefix("/api/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    Some(match (method, parts.as_slice()) {
        ("GET" | "HEAD", _) => return None,
        (_, ["login" | "logout"]) | (_, ["ble", "provision"]) => return None,
        (_, ["admin", "first-account"]) => return None,
        (_, ["displays", _, "poe-plus-setup"]) => return None,
        // The command line telling the server what it sent: not a web action
        (_, ["displays", _, "sent"]) => return None,
        ("POST", ["displays"]) => "Added a display to emdx",
        ("PATCH", ["displays", _]) => "Changed its saved details in emdx",
        ("DELETE", ["displays", _]) => "Removed it from emdx",
        ("POST", ["displays", _, "default"]) => "Made it the default display",
        ("PUT", ["displays", _, "settings"]) => "Changed its settings",
        ("POST", ["displays", _, "wake"]) => "Sent Wake-on-LAN",
        ("POST", ["displays", _, "sleep"]) => "Put it to sleep",
        ("POST", ["displays", _, "image"]) => "Sent an image",
        ("POST", ["displays", _, "slideshow"]) => "Sent a slideshow",
        ("PUT", ["displays", _, "slideshow", "saved"]) => "Saved its slideshow",
        ("POST", ["displays", _, "slideshow", "send"]) => "Sent its saved slideshow",
        ("POST", ["displays", _, "schedule"]) => "Sent a schedule",
        ("POST", ["displays", _, "identify"]) => "Showed the identification image",
        ("POST", ["displays", _, "refresh-now"]) => "Refreshed the screen",
        ("POST", ["displays", _, "empty-storage"]) => "Emptied its storage",
        ("POST", ["displays", _, "pairing-mode"]) => "Put it in pairing mode",
        ("POST", ["displays", _, "change-pin"]) => "Changed the display PIN",
        ("POST", ["displays", _, "thumbnail"]) => "Asked it for a thumbnail",
        ("POST", ["displays", _, "reset"]) => "Reset it",
        ("POST", ["displays", _, "forget"]) => "Factory reset it and removed it from emdx",
        ("POST", ["wifi", "scan"]) => "Scanned for Wi-Fi networks",
        ("PUT", ["admin", "settings"]) => "Changed the web interface's settings",
        ("POST", ["admin", "accounts"]) => "Added an account",
        ("PATCH", ["admin", "accounts", _]) => "Changed an account",
        ("DELETE", ["admin", "accounts", _]) => "Removed an account",
        _ => "Other change",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entries_are_kept_newest_first_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        for (i, display) in ["lobby", "hall", "lobby"].iter().enumerate() {
            let mut e = Entry::new(Some("alice"), Some(display), &format!("action {i}"));
            e.ok = i != 1;
            record(&file, &e, DEFAULT_DAYS).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let all = read(&file, None, 10).unwrap();
        let actions: Vec<_> = all.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, ["action 2", "action 1", "action 0"]);
        assert!(!all[1].ok);
        let lobby = read(&file, Some("lobby"), 10).unwrap();
        assert_eq!(lobby.len(), 2);
        assert_eq!(read(&file, None, 1).unwrap().len(), 1);
    }

    #[test]
    fn a_damaged_line_is_skipped_and_no_file_is_no_history() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        assert!(read(&file, None, 10).unwrap().is_empty());
        record(&file, &Entry::new(None, None, "first"), DEFAULT_DAYS).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b"{not json\n")
            .unwrap();
        record(&file, &Entry::new(None, None, "second"), DEFAULT_DAYS).unwrap();
        let actions: Vec<_> = read(&file, None, 10)
            .unwrap()
            .into_iter()
            .map(|e| e.action)
            .collect();
        assert_eq!(actions, ["second", "first"]);
    }

    #[test]
    fn pins_and_passwords_are_never_kept() {
        let asked = json!({
            "name": "lobby", "pin": "123456", "displayPin": "654321",
            "pairingPin": "111111", "newPin": "222222", "password": "secret",
            "nested": { "wifiPassword": "x", "ssid": "Office" },
            "sleepTime": "30",
        });
        let kept = redact(&asked);
        assert_eq!(
            kept,
            json!({ "name": "lobby", "nested": { "ssid": "Office" }, "sleepTime": "30" })
        );
        let text = kept.to_string();
        for secret in ["123456", "654321", "111111", "222222", "secret"] {
            assert!(!text.contains(secret));
        }
    }

    #[test]
    fn requests_are_named_and_reads_are_not_recorded() {
        assert_eq!(action_of("GET", "/api/displays/lobby/status"), None);
        assert_eq!(action_of("POST", "/api/login"), None);
        assert_eq!(action_of("POST", "/api/displays/lobby/sent"), None);
        assert_eq!(action_of("POST", "/api/ble/provision"), None);
        assert_eq!(
            action_of("POST", "/api/displays/lobby/image"),
            Some("Sent an image")
        );
        assert_eq!(
            action_of("PUT", "/api/displays/lobby/settings"),
            Some("Changed its settings")
        );
        assert_eq!(
            action_of("DELETE", "/api/displays/lobby"),
            Some("Removed it from emdx")
        );
        assert_eq!(action_of("POST", "/api/something-new"), Some("Other change"));
        assert_eq!(action_of("POST", "/elsewhere"), None);
    }

    #[test]
    fn entries_older_than_the_retention_go() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        let now = chrono::Local::now();
        for (days_ago, action) in [(20, "old"), (15, "older than two weeks"), (13, "recent"), (0, "today")] {
            let mut e = Entry::new(None, None, action);
            e.at = (now - chrono::Duration::days(days_ago))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .unwrap()
                .write_all(format!("{}\n", serde_json::to_string(&e).unwrap()).as_bytes())
                .unwrap();
        }
        // An older rotated file, all past it: removed
        let mut old = Entry::new(None, None, "rotated");
        old.at = (now - chrono::Duration::days(30)).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        std::fs::write(file.with_extension("jsonl.1"), format!("{}\n", serde_json::to_string(&old).unwrap())).unwrap();

        prune(&file, DEFAULT_DAYS, now).unwrap();
        let actions: Vec<_> = read(&file, None, 10).unwrap().into_iter().map(|e| e.action).collect();
        assert_eq!(actions, ["today", "recent"]);
        assert!(!file.with_extension("jsonl.1").exists());
        // A shorter retention keeps less
        prune(&file, 1, now).unwrap();
        let actions: Vec<_> = read(&file, None, 10).unwrap().into_iter().map(|e| e.action).collect();
        assert_eq!(actions, ["today"]);
    }

    #[test]
    fn retention_is_two_weeks_unless_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = WebSettings::path(&dir.path().join("config.json"));
        assert_eq!(WebSettings::load(&file).unwrap().history_days, 14);
        WebSettings { history_days: 30 }.save(&file).unwrap();
        assert_eq!(WebSettings::load(&file).unwrap().history_days, 30);
        assert!(WebSettings { history_days: 0 }.save(&file).is_err());
        assert!(WebSettings { history_days: MAX_DAYS + 1 }.save(&file).is_err());
    }

    #[test]
    fn huge_fields_are_cut_and_torn_lines_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        let mut e = Entry::new(Some(&"u".repeat(20_000_000)), Some(&"d".repeat(1000)), &"a".repeat(1000));
        e.details = Some(serde_json::json!({ "x": "y".repeat(100_000) }));
        e.error = Some("e".repeat(100_000));
        record(&file, &e, DEFAULT_DAYS).unwrap();
        assert!(std::fs::metadata(&file).unwrap().len() < 2000, "kept small");
        // A line that isn't even text (torn by a crash): skipped
        std::fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"\xff\xfe{\n").unwrap();
        record(&file, &Entry::new(None, None, "after"), DEFAULT_DAYS).unwrap();
        let entries = read(&file, None, 10).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].user.as_deref().map(|u| u.chars().count()), Some(MAX_NAME + 1));
        assert_eq!(entries[1].details, Some(serde_json::json!({ "truncated": true })));
    }

    #[test]
    fn a_big_file_is_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        std::fs::write(&file, vec![b'x'; (MAX_BYTES + 1) as usize]).unwrap();
        record(&file, &Entry::new(None, None, "after"), DEFAULT_DAYS).unwrap();
        assert!(file.with_extension("jsonl.1").exists());
        assert!(std::fs::metadata(&file).unwrap().len() < 1000);
    }
}
