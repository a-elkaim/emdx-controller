//! Accounts for the web interface (`emdx serve`), managed with `emdx users`.
//!
//! While none is defined, the web interface stays open as before. Once one is, every
//! page request and API call needs a login, and the history (see [`crate::history`])
//! records who did what. The command line never asks for one: whoever runs `emdx`
//! already has the settings file.
//!
//! Accounts live in `users.json` next to the saved displays, readable by the owner
//! only, with bcrypt password hashes. Sessions live in the server's memory: a
//! restart logs everyone out.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// bcrypt work factor: about a quarter of a second per check, which also slows down
/// password guessing. Tests use the lowest one.
#[cfg(not(test))]
const COST: u32 = 12;
#[cfg(test)]
const COST: u32 = 4;

/// Shortest password accepted
pub(crate) const MIN_PASSWORD: usize = 8;

/// A session ends after this long without a request
pub(crate) const IDLE: Duration = Duration::from_secs(12 * 3600);

/// The session cookie
pub(crate) const COOKIE: &str = "emdx_session";

/// After this many wrong passwords for one account within [`LOCKOUT`], that account
/// refuses logins for the rest of it
const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Account {
    /// bcrypt hash of the password
    pub hash: String,
    /// When it was created (local time, RFC 3339)
    #[serde(default)]
    pub created: String,
    /// May change the web interface's own settings (the admin panel): history
    /// retention. The first account is one.
    #[serde(default)]
    pub admin: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Accounts {
    #[serde(default)]
    pub users: BTreeMap<String, Account>,
}

/// `users.json`, next to the saved displays
pub(crate) fn path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("users.json")
}

/// Names: 1-32 letters, digits, `.`, `_`, `-` or `@`
pub(crate) fn validate_name(name: &str) -> Result<()> {
    let ok = (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@'));
    if !ok {
        bail!("invalid user name {name:?}: use 1-32 letters, digits, '.', '_', '-' or '@'");
    }
    Ok(())
}

pub(crate) fn validate_password(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD {
        bail!("the password must be at least {MIN_PASSWORD} characters long");
    }
    // bcrypt only uses the first 72 bytes: a longer one would be partly ignored
    if password.len() > 72 {
        bail!("the password must be at most 72 bytes long");
    }
    Ok(())
}

impl Accounts {
    /// No file yet: no accounts
    pub(crate) fn load(path: &Path) -> Result<Accounts> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid accounts file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Accounts::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        crate::config::write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Add an account; the first one is always an admin (someone must be)
    pub(crate) fn add(&mut self, name: &str, password: &str, admin: bool) -> Result<()> {
        validate_name(name)?;
        if self.users.contains_key(name) {
            bail!("a user named {name:?} already exists (`emdx users passwd {name}` changes its password)");
        }
        validate_password(password)?;
        let admin = admin || self.users.is_empty();
        self.users.insert(
            name.to_string(),
            Account {
                hash: bcrypt::hash(password, COST)?,
                created: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                admin,
            },
        );
        Ok(())
    }

    /// Make an account an admin or not; the last admin stays one
    pub(crate) fn set_admin(&mut self, name: &str, admin: bool) -> Result<()> {
        if !admin && self.admins().collect::<Vec<_>>() == [name] {
            bail!("{name:?} is the only admin: make another account one first");
        }
        self.users
            .get_mut(name)
            .with_context(|| format!("no user named {name:?}"))?
            .admin = admin;
        Ok(())
    }

    pub(crate) fn is_admin(&self, name: &str) -> bool {
        self.users.get(name).is_some_and(|a| a.admin)
    }

    fn admins(&self) -> impl Iterator<Item = &str> {
        self.users
            .iter()
            .filter(|(_, a)| a.admin)
            .map(|(n, _)| n.as_str())
    }

    pub(crate) fn set_password(&mut self, name: &str, password: &str) -> Result<()> {
        validate_password(password)?;
        let account = self
            .users
            .get_mut(name)
            .with_context(|| format!("no user named {name:?}"))?;
        account.hash = bcrypt::hash(password, COST)?;
        Ok(())
    }

    /// Remove an account; the last admin only goes with every other account
    pub(crate) fn remove(&mut self, name: &str) -> Result<()> {
        if self.users.len() > 1 && self.admins().collect::<Vec<_>>() == [name] {
            bail!("{name:?} is the only admin: make another account one first");
        }
        self.users
            .remove(name)
            .map(drop)
            .with_context(|| format!("no user named {name:?}"))
    }

    /// Whether `password` is `name`'s. An unknown name takes as long as a wrong
    /// password, so the answer time doesn't tell which names exist.
    pub(crate) fn check(&self, name: &str, password: &str) -> bool {
        // A hash of nothing anyone can type, made once, to check against
        static DECOY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        match self.users.get(name) {
            Some(account) => bcrypt::verify(password, &account.hash).unwrap_or(false),
            None => {
                let decoy = DECOY.get_or_init(|| {
                    bcrypt::hash(uuid::Uuid::new_v4().to_string(), COST).unwrap_or_default()
                });
                let _ = bcrypt::verify(password, decoy);
                false
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.users.is_empty()
    }
}

/// A session ended by "Remember me": kept this long after its last use
pub(crate) const REMEMBERED: Duration = Duration::from_secs(30 * 24 * 3600);

/// How often a remembered session's last use is written down (at most)
const SAVE_SEEN_EVERY: u64 = 600;

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    user: String,
    /// The password hash it was opened with: a changed password ends it
    hash: String,
    /// Last use, in seconds since 1970 (a remembered one outlives this process)
    last_seen: u64,
    /// "Remember me": kept [`REMEMBERED`], across restarts of the server
    #[serde(default)]
    remember: bool,
    /// When `last_seen` was last written to the file
    #[serde(skip)]
    saved_seen: u64,
    /// The order sessions were opened in, which one is the oldest among those used
    /// in the same second
    #[serde(default)]
    serial: u64,
}

fn next_serial() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Session {
    fn expired(&self, now: u64) -> bool {
        let limit = if self.remember { REMEMBERED } else { IDLE };
        now.saturating_sub(self.last_seen) >= limit.as_secs()
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What a session is known by here and on disk: the SHA-256 of its token, so the
/// file of remembered sessions holds nothing a browser could send
fn fingerprint(token: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// At most this many open sessions per account: a new one ends its oldest
pub(crate) const MAX_SESSIONS_PER_USER: usize = 20;

/// At most this many (account, client) password-attempt counters are kept
const MAX_FAILURE_ENTRIES: usize = 10_000;

/// Outcome of counting a login attempt before checking the password
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attempt {
    /// May run the password check
    Allowed,
    /// Client is locked out for this account; `first` is true only on the first
    /// refused attempt in this lockout window (so the history records it without
    /// letting repeated retries flood and rotate the log)
    LockedOut { first: bool },
}

/// The open sessions, and the password attempts counted per account and client
#[derive(Default)]
pub(crate) struct Sessions {
    /// By token fingerprint
    open: Mutex<HashMap<String, Session>>,
    /// By (account, client address): attempts, since when
    failures: Mutex<HashMap<(String, String), (u32, Instant)>>,
    /// Where remembered sessions are kept (`sessions.json`), if anywhere
    store: Option<PathBuf>,
    /// Serializes writes of that file; always acquired before `open` (never while
    /// holding `open`), and `open` is released before disk I/O
    saving: Mutex<()>,
}

/// `sessions.json`, next to the saved displays
pub(crate) fn sessions_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("sessions.json")
}

/// The remembered sessions, as written to the file
type Snapshot = HashMap<String, Session>;

fn remembered(open: &HashMap<String, Session>) -> Snapshot {
    open.iter()
        .filter(|(_, s)| s.remember)
        .map(|(k, s)| (k.clone(), s.clone()))
        .collect()
}

impl Sessions {
    /// Sessions that keep the remembered ones in `path`, with those saved there
    /// before (a damaged file only loses them)
    pub(crate) fn with_store(path: PathBuf) -> Sessions {
        let now = now_secs();
        let saved: HashMap<String, Session> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let open = saved
            .into_iter()
            .filter(|(_, s)| s.remember && !s.expired(now))
            .map(|(k, mut s)| {
                s.saved_seen = s.last_seen;
                (k, s)
            })
            .collect();
        Sessions {
            open: Mutex::new(open),
            store: Some(path),
            ..Sessions::default()
        }
    }

    /// Write the current remembered sessions down, serialized under `saving` so a
    /// slower write can never overwrite a newer state with a stale snapshot. `open`
    /// is held only long enough to clone the remembered entries, never across I/O.
    fn save_blocking(&self) {
        let Some(path) = &self.store else { return };
        let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            remembered(&open)
        };
        let written = serde_json::to_vec_pretty(&snapshot)
            .map_err(anyhow::Error::from)
            .and_then(|body| crate::config::write_private(path, &body));
        if let Err(e) = written {
            emdx_controller::say_err!("⚠️  Couldn't save the remembered logins: {e:#}");
        }
    }

    async fn save_async(self: &Arc<Self>) {
        if self.store.is_none() {
            return;
        }
        let sessions = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || sessions.save_blocking()).await;
    }

    /// A new session for `user` (checked already): its token, for the cookie.
    /// `remember`: kept 30 days from its last use, across restarts. An account has
    /// at most [`MAX_SESSIONS_PER_USER`]: a new one ends its oldest.
    pub(crate) async fn open_session(
        self: &Arc<Self>,
        user: &str,
        accounts: &Accounts,
        remember: bool,
    ) -> String {
        let (token, dirty) = self.open_inner(user, accounts, remember);
        if dirty {
            self.save_async().await;
        }
        token
    }

    #[cfg(test)]
    fn open(&self, user: &str, accounts: &Accounts, remember: bool) -> String {
        let (token, dirty) = self.open_inner(user, accounts, remember);
        if dirty {
            self.save_blocking();
        }
        token
    }

    fn open_inner(&self, user: &str, accounts: &Accounts, remember: bool) -> (String, bool) {
        // 244 random bits
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let hash = accounts
            .users
            .get(user)
            .map(|a| a.hash.clone())
            .unwrap_or_default();
        let now = now_secs();
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let mut ended_remembered = false;
        open.retain(|_, s| {
            if s.expired(now) {
                ended_remembered |= s.remember;
                false
            } else {
                true
            }
        });
        loop {
            let mine: Vec<(&String, &Session)> = open.iter().filter(|(_, s)| s.user == user).collect();
            if mine.len() < MAX_SESSIONS_PER_USER {
                break;
            }
            let oldest = mine
                .iter()
                .min_by_key(|(_, s)| (s.last_seen, s.serial))
                .map(|(k, _)| (*k).clone());
            if let Some(gone) = oldest.and_then(|k| open.remove(&k)) {
                ended_remembered |= gone.remember;
            }
        }
        open.insert(
            fingerprint(&token),
            Session {
                user: user.to_string(),
                hash,
                last_seen: now,
                remember,
                saved_seen: now,
                serial: next_serial(),
            },
        );
        drop(open);
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(u, _), _| u != user);
        (token, remember || ended_remembered)
    }

    /// The user of a session still valid: not idle too long, its account still there
    /// with the same password. Refreshes its idle time, persisting off the request
    /// thread when needed.
    pub(crate) async fn user_session(
        self: &Arc<Self>,
        token: &str,
        accounts: &Accounts,
    ) -> Option<String> {
        let (user, dirty) = self.user_at_inner(token, accounts, now_secs());
        if dirty {
            self.save_async().await;
        }
        user
    }

    #[cfg(test)]
    fn user(&self, token: &str, accounts: &Accounts) -> Option<String> {
        self.user_at(token, accounts, now_secs())
    }

    #[cfg(test)]
    fn user_at(&self, token: &str, accounts: &Accounts, now: u64) -> Option<String> {
        let (user, dirty) = self.user_at_inner(token, accounts, now);
        if dirty {
            self.save_blocking();
        }
        user
    }

    fn user_at_inner(&self, token: &str, accounts: &Accounts, now: u64) -> (Option<String>, bool) {
        let key = fingerprint(token);
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = open.get_mut(&key) else {
            return (None, false);
        };
        let valid = !session.expired(now)
            && accounts
                .users
                .get(&session.user)
                .is_some_and(|a| a.hash == session.hash);
        if !valid {
            let gone = open.remove(&key);
            return (None, gone.is_some_and(|s| s.remember));
        }
        session.last_seen = now;
        let user = session.user.clone();
        let mut dirty = false;
        if session.remember && now.saturating_sub(session.saved_seen) >= SAVE_SEEN_EVERY {
            session.saved_seen = now;
            dirty = true;
        }
        (Some(user), dirty)
    }

    pub(crate) async fn close_session(self: &Arc<Self>, token: &str) -> Option<String> {
        let (user, dirty) = self.close_inner(token);
        if dirty {
            self.save_async().await;
        }
        user
    }

    #[cfg(test)]
    fn close(&self, token: &str) -> Option<String> {
        let (user, dirty) = self.close_inner(token);
        if dirty {
            self.save_blocking();
        }
        user
    }

    fn close_inner(&self, token: &str) -> (Option<String>, bool) {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gone) = open.remove(&fingerprint(token)) else {
            return (None, false);
        };
        (Some(gone.user), gone.remember)
    }

    /// Before checking a password: counts the attempt at once (so attempts sent at
    /// the same time are all counted), and says whether it may be checked: locked
    /// out after [`MAX_FAILURES`] attempts within [`LOCKOUT`] for this account *from
    /// this client* (so nobody can lock an account out from elsewhere). Names that
    /// are no account are not counted: the map only grows with real accounts, and is
    /// capped anyway.
    pub(crate) fn begin_attempt(&self, user: &str, client: &str, account_exists: bool) -> Attempt {
        if !account_exists {
            return Attempt::Allowed;
        }
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.retain(|_, (_, since)| since.elapsed() < LOCKOUT);
        let key = (user.to_string(), client.to_string());
        if !failures.contains_key(&key) && failures.len() >= MAX_FAILURE_ENTRIES {
            // Full: the oldest counter goes
            if let Some(oldest) = failures
                .iter()
                .min_by_key(|(_, (_, since))| *since)
                .map(|(k, _)| k.clone())
            {
                failures.remove(&oldest);
            }
        }
        let entry = failures.entry(key).or_insert((0, Instant::now()));
        if entry.0 >= MAX_FAILURES {
            let first = entry.0 == MAX_FAILURES;
            if first {
                entry.0 += 1;
            }
            return Attempt::LockedOut { first };
        }
        entry.0 += 1;
        Attempt::Allowed
    }
}

/// The session token in a `Cookie:` header, if any
pub(crate) fn token_in(cookies: &str) -> Option<&str> {
    cookies
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE)
        .map(|(_, value)| value.trim())
        .filter(|v| !v.is_empty())
}

/// `Set-Cookie` for a new session, or with `None` one that ends it. HttpOnly (no
/// script reads it) and SameSite=Strict (no other site's page sends it).
///
/// `remember`: kept by the browser for [`REMEMBERED`]; otherwise it goes when the
/// browser closes.
///
/// `secure`: only sent over HTTPS (`emdx serve --secure-cookie`, behind an HTTPS
/// reverse proxy).
pub(crate) fn set_cookie(token: Option<&str>, remember: bool, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    match (token, remember) {
        (Some(t), true) => format!(
            "{COOKIE}={t}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
            REMEMBERED.as_secs()
        ),
        (Some(t), false) => format!("{COOKIE}={t}; Path=/; HttpOnly; SameSite=Strict{secure}"),
        (None, _) => format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}"),
    }
}

/// Change the accounts file in one go, under a lock shared by every emdx process
/// (`emdx users` and `emdx serve`): two changes at the same time are both kept
pub(crate) fn update<T>(path: &Path, change: impl FnOnce(&mut Accounts) -> Result<T>) -> Result<T> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let lock = options
        .open(path.with_extension("json.lock"))
        .with_context(|| format!("locking {}", path.display()))?;
    // flock on Unix, LockFileEx on Windows; released when `lock` closes
    if let Err(e) = lock.lock() {
        bail!("locking {}: {e}", path.display());
    }
    let mut accounts = Accounts::load(path)?;
    let out = change(&mut accounts)?;
    accounts.save(path)?;
    drop(lock);
    Ok(out)
}

// ─── `emdx users` ────────────────────────────────────────────────────────────

#[derive(clap::Subcommand, Debug)]
pub(crate) enum UsersCommand {
    /// List the accounts of the web interface
    List,
    /// Add an account (the password is asked twice, hidden). The first one is an
    /// admin: it can also change the web interface's settings (history retention).
    Add {
        name: String,
        /// Make it an admin
        #[arg(long)]
        admin: bool,
        /// Read the password from the standard input instead (one line)
        #[arg(long)]
        password_stdin: bool,
    },
    /// Make an account an admin or a plain user (there is always one admin)
    Role {
        name: String,
        #[arg(value_parser = ["admin", "user"])]
        role: String,
    },
    /// Change an account's password (its open sessions end)
    Passwd {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Remove an account (its open sessions end). With none left, the web
    /// interface is open without a login again.
    Remove { name: String },
}

pub(crate) fn run(command: UsersCommand) -> Result<()> {
    let path = path(&crate::config::default_path()?);
    // Passwords are asked before the file is locked: nobody waits on someone typing
    match command {
        UsersCommand::List => {
            let accounts = Accounts::load(&path)?;
            if accounts.is_empty() {
                println!(
                    "No accounts: the web interface (emdx serve) needs no login. \
                     `emdx users add <name>` creates one."
                );
            }
            for (name, account) in &accounts.users {
                println!(
                    "{name}{}  (created {})",
                    if account.admin { "  [admin]" } else { "" },
                    account.created
                );
            }
        }
        UsersCommand::Add {
            name,
            admin,
            password_stdin,
        } => {
            validate_name(&name)?;
            if Accounts::load(&path)?.users.contains_key(&name) {
                bail!("a user named {name:?} already exists");
            }
            let password = read_password(password_stdin)?;
            let (first, is_admin) = update(&path, |a| {
                let first = a.is_empty();
                a.add(&name, &password, admin)?;
                Ok((first, a.is_admin(&name)))
            })?;
            println!("✅ Added {name:?}{}", if is_admin { " (admin)" } else { "" });
            if first {
                println!(
                    "   The web interface now asks for a login, also a running `emdx serve` \
                     (no restart needed). Its history records who did what."
                );
            }
        }
        UsersCommand::Passwd {
            name,
            password_stdin,
        } => {
            if !Accounts::load(&path)?.users.contains_key(&name) {
                bail!("no user named {name:?}");
            }
            let password = read_password(password_stdin)?;
            update(&path, |a| a.set_password(&name, &password))?;
            println!("✅ Password of {name:?} changed (its open sessions are over)");
        }
        UsersCommand::Role { name, role } => {
            update(&path, |a| a.set_admin(&name, role == "admin"))?;
            println!("✅ {name:?} is now {}", if role == "admin" { "an admin" } else { "a plain user" });
        }
        UsersCommand::Remove { name } => {
            let empty = update(&path, |a| {
                a.remove(&name)?;
                Ok(a.is_empty())
            })?;
            println!("✅ Removed {name:?}");
            if empty {
                println!("   No account left: the web interface needs no login any more.");
            }
        }
    }
    Ok(())
}

fn read_password(from_stdin: bool) -> Result<String> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let password = line.trim_end_matches(['\n', '\r']).to_string();
        validate_password(&password)?;
        return Ok(password);
    }
    let first = rpassword::prompt_password(format!(
        "Password (at least {MIN_PASSWORD} characters, hidden): "
    ))?;
    validate_password(&first)?;
    let again = rpassword::prompt_password("Enter it again: ")?;
    if first != again {
        bail!("the two passwords differ");
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_passwords_are_checked() {
        assert!(validate_name("alice").is_ok());
        assert!(validate_name("a.b_c-d@site").is_ok());
        for bad in ["", "with space", "é", &"x".repeat(33), "a/b"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_password("12345678").is_ok());
        assert!(validate_password("1234567").is_err());
        assert!(validate_password(&"x".repeat(73)).is_err());
    }

    #[test]
    fn accounts_are_saved_hashed_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        let mut accounts = Accounts::load(&file).unwrap();
        assert!(accounts.is_empty());
        accounts.add("alice", "correct horse", false).unwrap();
        assert!(accounts.add("alice", "another one", false).is_err(), "no duplicate");
        accounts.save(&file).unwrap();

        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("correct horse"), "never the password itself");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let loaded = Accounts::load(&file).unwrap();
        assert!(loaded.check("alice", "correct horse"));
        assert!(!loaded.check("alice", "wrong horse"));
        assert!(!loaded.check("bob", "correct horse"), "unknown user");
    }

    #[test]
    fn passwords_change_and_accounts_go() {
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        accounts.set_password("alice", "second password").unwrap();
        assert!(!accounts.check("alice", "first password"));
        assert!(accounts.check("alice", "second password"));
        assert!(accounts.set_password("bob", "whatever123").is_err());
        accounts.remove("alice").unwrap();
        assert!(accounts.remove("alice").is_err());
        assert!(accounts.is_empty());
    }

    #[test]
    fn there_is_always_an_admin() {
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        assert!(accounts.is_admin("alice"), "the first account is an admin");
        accounts.add("bob", "second password", false).unwrap();
        assert!(!accounts.is_admin("bob"));
        assert!(accounts.set_admin("alice", false).is_err(), "the only admin");
        assert!(accounts.remove("alice").is_err(), "the only admin, others left");
        accounts.set_admin("bob", true).unwrap();
        accounts.set_admin("alice", false).unwrap();
        accounts.remove("alice").unwrap();
        // The last account may go, admin or not
        accounts.remove("bob").unwrap();
        assert!(accounts.is_empty());
    }

    #[test]
    fn a_session_ends_with_its_account_or_password() {
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        let sessions = Sessions::default();
        let token = sessions.open("alice", &accounts, false);
        assert_eq!(token.len(), 64);
        assert_eq!(sessions.user(&token, &accounts).as_deref(), Some("alice"));
        assert_eq!(sessions.user("forged", &accounts), None);

        // A new password ends the sessions opened with the old one
        let mut changed = accounts.clone();
        changed.set_password("alice", "second password").unwrap();
        assert_eq!(sessions.user(&token, &changed), None);

        let token = sessions.open("alice", &accounts, false);
        let mut removed = accounts.clone();
        removed.remove("alice").unwrap();
        assert_eq!(sessions.user(&token, &removed), None);

        let token = sessions.open("alice", &accounts, false);
        assert_eq!(sessions.close(&token).as_deref(), Some("alice"));
        assert_eq!(sessions.user(&token, &accounts), None);
    }

    #[test]
    fn attempts_are_counted_before_checking_per_account_and_client() {
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        let sessions = Sessions::default();
        // Sent at the same time: each counts before its check, so the sixth is refused
        for _ in 0..MAX_FAILURES {
            assert_eq!(sessions.begin_attempt("alice", "10.0.0.9", true), Attempt::Allowed);
        }
        assert_eq!(
            sessions.begin_attempt("alice", "10.0.0.9", true),
            Attempt::LockedOut { first: true }
        );
        // Repeated retries while locked out stay refused without flagging first again
        assert_eq!(
            sessions.begin_attempt("alice", "10.0.0.9", true),
            Attempt::LockedOut { first: false }
        );
        // Somebody else, elsewhere: not locked out by those attempts
        assert_eq!(sessions.begin_attempt("alice", "127.0.0.1", true), Attempt::Allowed);
        // Names that are no account are never counted (the map can't be filled with them)
        for _ in 0..100 {
            assert_eq!(sessions.begin_attempt("nobody", "10.0.0.9", false), Attempt::Allowed);
        }
        assert_eq!(sessions.failures.lock().unwrap().len(), 2);
        // A login clears the account's counters
        sessions.open("alice", &accounts, false);
        assert_eq!(sessions.begin_attempt("alice", "10.0.0.9", true), Attempt::Allowed);
    }

    #[tokio::test]
    async fn concurrent_remembered_sessions_are_all_saved_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = sessions_path(&dir.path().join("config.json"));
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        let sessions = Arc::new(Sessions::with_store(store.clone()));
        let handles: Vec<_> = (0..12)
            .map(|_| {
                let (sessions, accounts) = (Arc::clone(&sessions), accounts.clone());
                tokio::spawn(async move { sessions.open_session("alice", &accounts, true).await })
            })
            .collect();
        let mut tokens = Vec::new();
        for h in handles {
            tokens.push(h.await.unwrap());
        }
        let reloaded = Sessions::with_store(store);
        for token in &tokens {
            assert_eq!(reloaded.user(token, &accounts).as_deref(), Some("alice"));
        }
    }

    #[test]
    fn an_account_keeps_at_most_twenty_sessions() {
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        let sessions = Sessions::default();
        let first = sessions.open("alice", &accounts, false);
        for _ in 0..MAX_SESSIONS_PER_USER {
            sessions.open("alice", &accounts, false);
        }
        assert_eq!(sessions.open.lock().unwrap().len(), MAX_SESSIONS_PER_USER);
        // The oldest went
        assert_eq!(sessions.user(&first, &accounts), None);
    }

    #[test]
    fn changes_from_two_processes_at_once_are_both_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("config.json"));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let file = file.clone();
                std::thread::spawn(move || {
                    update(&file, |a| a.add(&format!("user{i}"), "long enough", false)).unwrap();
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(Accounts::load(&file).unwrap().users.len(), 8);
    }

    #[test]
    fn remembered_sessions_last_30_days_and_outlive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = sessions_path(&dir.path().join("config.json"));
        let mut accounts = Accounts::default();
        accounts.add("alice", "first password", false).unwrap();
        let sessions = Sessions::with_store(store.clone());
        let kept = sessions.open("alice", &accounts, true);
        let brief = sessions.open("alice", &accounts, false);

        // On disk: only the remembered one, and never its token
        let text = std::fs::read_to_string(&store).unwrap();
        assert!(!text.contains(&kept) && !text.contains(&brief));
        assert!(text.contains(&fingerprint(&kept)) && !text.contains(&fingerprint(&brief)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&store).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // A restart: the remembered one is still there, the other is gone
        let restarted = Sessions::with_store(store.clone());
        assert_eq!(restarted.user(&kept, &accounts).as_deref(), Some("alice"));
        assert_eq!(restarted.user(&brief, &accounts), None);

        // Idle limits: 12 hours, or 30 days when remembered
        let now = now_secs();
        let hours = |h: u64| now + h * 3600;
        let short = restarted.open("alice", &accounts, false);
        assert_eq!(restarted.user_at(&short, &accounts, hours(13)), None);
        assert_eq!(restarted.user_at(&kept, &accounts, hours(29 * 24)).as_deref(), Some("alice"));
        assert_eq!(restarted.user_at(&kept, &accounts, hours(29 * 24 + 30 * 24 + 1)), None);

        // Logging out removes it from the file too
        let again = restarted.open("alice", &accounts, true);
        restarted.close(&again);
        assert!(!std::fs::read_to_string(&store).unwrap().contains(&fingerprint(&again)));
    }

    #[test]
    fn the_session_cookie_is_found_and_strict() {
        assert_eq!(token_in("a=1; emdx_session=abc ; b=2"), Some("abc"));
        assert_eq!(token_in("emdx_session="), None);
        assert_eq!(token_in("other=1"), None);
        let set = set_cookie(Some("abc"), false, false);
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"));
        assert!(set_cookie(None, false, false).contains("Max-Age=0"));
        assert!(!set.contains("Max-Age"), "ends with the browser");
        assert!(set_cookie(Some("abc"), true, false).contains("Max-Age=2592000"), "30 days");
        assert!(!set.contains("Secure"));
        assert!(set_cookie(Some("abc"), false, true).ends_with("; Secure"), "--secure-cookie");
    }
}
