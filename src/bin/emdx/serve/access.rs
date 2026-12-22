//! Logins, the history and request checks of the web interface: the middleware that
//! refuses requests from other sites and unexpected host names ([`check_origin`]),
//! the one that asks for a session once accounts exist ([`require_login`]), the one
//! that records every change ([`record_history`]), and their endpoints (`/api/login`,
//! `/api/logout`, `/api/me`, `/api/history`, `/api/admin/…`).

use std::net::SocketAddr;

use axum::{
    body::HttpBody as _,
    extract::{ConnectInfo, Request},
    http::HeaderValue,
    middleware::Next,
};

use super::*;
use crate::{
    accounts::{self, Accounts},
    history::{self, Entry, WebSettings},
};

/// Who made a request: the account, or `None` while there are none (or for the
/// pages and the endpoints open without a login); and whether it may use the admin
/// panel (everyone while there are no accounts, as everything is open then)
#[derive(Clone, Debug, Default)]
pub(super) struct CurrentUser {
    pub name: Option<String>,
    pub admin: bool,
}

/// The header the command line sends its key in (see [`super::serve_url_file`])
pub(crate) const CLI_KEY_HEADER: &str = "x-emdx-key";

/// The header every change must carry (`X-Requested-With: emdx`). A page of another
/// site can't add it without the browser asking this server first (a CORS
/// preflight), which it never allows: so no other site can make changes here.
pub(crate) const REQUESTED_WITH: (&str, &str) = ("x-requested-with", "emdx");

/// Biggest JSON body read for the history (bigger ones are refused)
const MAX_JSON_BODY: usize = 1024 * 1024;

/// Biggest error answer read to record why a change failed
const MAX_ERROR_BODY: u64 = 64 * 1024;

/// Password checks running at the same time, at most (each takes a quarter of a
/// second of processor): more wait their turn
static CHECKING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

impl App {
    pub(super) fn accounts(&self) -> Result<Accounts, ApiError> {
        Accounts::load(&accounts::path(&self.config_path)).map_err(ApiError::internal)
    }

    pub(super) fn web_settings(&self) -> WebSettings {
        WebSettings::load(&WebSettings::path(&self.config_path)).unwrap_or_default()
    }

    /// Add to the history, on this thread (outside the server's request threads);
    /// a history that can't be written is reported, never fatal
    pub(super) fn record_blocking(&self, entry: &Entry) {
        let keep = self.web_settings().history_days;
        if let Err(e) = history::record(&history::path(&self.config_path), entry, keep) {
            emdx_controller::say_err!("⚠️  Couldn't add to the history: {e:#}");
        }
    }

    /// Add to the history without holding up the server's request threads
    pub(super) async fn record(&self, entry: Entry) {
        let app = self.clone();
        let _ = tokio::task::spawn_blocking(move || app.record_blocking(&entry)).await;
    }
}

/// `host[:port]` → `host`, lowercase (`[::1]:3001` → `::1`)
fn host_name(host: &str) -> String {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else if host.matches(':').count() == 1 {
        host.split(':').next().unwrap_or_default()
    } else {
        host
    };
    name.to_ascii_lowercase()
}

/// This computer's name
#[cfg(unix)]
fn computer_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).ok().map(String::from)
}

/// This computer's name (its DNS host name, not the 15-character NetBIOS one)
#[cfg(windows)]
fn computer_name() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: writes at most `len` UTF-16 units into `buf`, and the count written to `len`
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    String::from_utf16(&buf[..(len as usize).min(buf.len())]).ok()
}

/// The host names this server answers to: this computer (`localhost`, its name,
/// its addresses) and those given with `--allowed-host`
pub(super) fn allowed_hosts(extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
    if let Some(name) = computer_name().filter(|n| !n.is_empty()) {
        names.push(name.to_ascii_lowercase());
        names.push(format!("{}.local", name.to_ascii_lowercase()));
    }
    names.extend(
        if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .map(|i| i.ip().to_string()),
    );
    names.extend(extra.iter().map(|h| host_name(h)).filter(|h| !h.is_empty()));
    names.sort();
    names.dedup();
    names
}

/// API requests are only taken for this server's own names (a page on another site
/// pointing its own name at this computer, "DNS rebinding", gets nothing), and
/// changes only from this server's own pages: same origin, and with
/// [`REQUESTED_WITH`], which other sites can't send. With accounts or without.
pub(super) async fn check_origin(State(app): State<App>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !path.starts_with("/api/") {
        return next.run(req).await;
    }
    let headers = req.headers();
    let text = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let host = text(header::HOST).unwrap_or_default();
    if !app.allowed_hosts.contains(&host_name(&host)) {
        return ApiError(
            StatusCode::FORBIDDEN,
            format!(
                "this server doesn't answer to the name {host:?}: start it with \
                 `--allowed-host {}` to use that name",
                host_name(&host)
            ),
            Some("host"),
        )
        .into_response();
    }
    let changes = !matches!(*req.method(), axum::http::Method::GET | axum::http::Method::HEAD);
    if changes {
        let refuse = |why: &str| {
            ApiError(StatusCode::FORBIDDEN, why.to_string(), Some("origin")).into_response()
        };
        if text(header::HeaderName::from_static("sec-fetch-site")).as_deref() == Some("cross-site") {
            return refuse("refused: a request from another site");
        }
        if let Some(origin) = text(header::ORIGIN) {
            let authority = origin.split("://").nth(1).unwrap_or_default();
            if !authority.eq_ignore_ascii_case(host.trim()) {
                return refuse("refused: a request from another site");
            }
        }
        let marked = headers
            .get(REQUESTED_WITH.0)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case(REQUESTED_WITH.1));
        if !marked {
            return refuse("refused: changes are only taken from emdx's own page (X-Requested-With: emdx)");
        }
    }
    next.run(req).await
}

/// Compare without stopping at the first difference (the time taken doesn't tell
/// how much of a key was right)
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let diff = a
        .iter()
        .zip(b)
        .fold(0u8, |acc, (&x, &y)| std::hint::black_box(acc | (x ^ y)));
    diff == 0
}

/// Whether `req` came directly from this computer: loopback address (including
/// IPv4-mapped IPv6 on a dual-stack socket) and not forwarded by a reverse proxy
fn is_local_request(client: IpAddr, headers: &axum::http::HeaderMap) -> bool {
    let loopback = match client {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    };
    loopback
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key(header::FORWARDED)
}

/// `/api/displays/{name}/sent`, exactly
fn is_cli_note(path: &str) -> bool {
    path.strip_prefix("/api/displays/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(name, rest)| !name.is_empty() && rest == "sent")
}

/// While no account exists, everything is open, as before accounts existed. Once
/// one does, every API call needs a session, except logging in and what the login
/// page needs; so does the command line's note of what it sent, which carries the
/// key from `serve.url` instead.
pub(super) async fn require_login(
    State(app): State<App>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let accounts = match app.accounts() {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if accounts.is_empty() {
        req.extensions_mut().insert(CurrentUser {
            name: None,
            admin: true,
        });
        return next.run(req).await;
    }
    let from_cli = is_cli_note(&path)
        && req
            .headers()
            .get(CLI_KEY_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|key| same_secret(key, &app.cli_key));
    let token = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(accounts::token_in)
        .map(str::to_string);
    let user = match token {
        Some(t) => app.sessions.user_session(&t, &accounts).await,
        None => None,
    };
    let open = !path.starts_with("/api/")
        || matches!(path.as_str(), "/api/login" | "/api/me" | "/api/features");
    if user.is_none() && !open && !from_cli {
        return ApiError(StatusCode::UNAUTHORIZED, "log in first".into(), Some("login"))
            .into_response();
    }
    let admin = user.as_deref().is_some_and(|u| accounts.is_admin(u));
    if user.is_some() && !admin && admin_only(req.method().as_str(), &path) {
        // A refused attempt at a change is kept too
        if let Some(action) = history::action_of(req.method().as_str(), &path) {
            let mut entry = Entry::new(user.as_deref(), super::display_of_request(&path), action);
            entry.ok = false;
            entry.error = Some("only an admin can do that".into());
            app.record(entry).await;
        }
        return not_admin().into_response();
    }
    req.extensions_mut().insert(CurrentUser { name: user, admin });
    next.run(req).await
}

/// What only an admin may do: manage the list of displays (add, set up, remove,
/// their saved details), and this web interface (history, settings, accounts).
/// Regular users work with the displays already saved: images, slideshows,
/// schedules, settings, sleep and wake, thumbnails, resets.
pub(super) fn admin_only(method: &str, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match (method, parts.as_slice()) {
        (_, ["admin", ..]) | (_, ["history"]) => true,
        // Adding a display: by address, found on the network, or set up over Bluetooth
        ("POST", ["displays"]) | (_, ["discover"]) | (_, ["ble", ..]) | (_, ["wifi", ..]) => true,
        // Its saved details, removing it, setting it up again
        ("PATCH" | "DELETE", ["displays", _]) => true,
        (_, ["displays", _, "default" | "forget" | "pairing-mode" | "poe-plus-setup"]) => true,
        _ => false,
    }
}

/// A JSON request body, whatever its letter case (`Application/JSON`) or flavour
/// (`application/merge-patch+json`): what axum's JSON reader takes too
fn is_json(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    mime == "application/json" || (mime.starts_with("application/") && mime.ends_with("+json"))
}

/// Every change made through the web interface goes to the history, with who made
/// it, what was asked (a JSON body, without its PINs and passwords) and whether it
/// worked. Reads are not recorded.
pub(super) async fn record_history(State(app): State<App>, req: Request, next: Next) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let Some(action) = history::action_of(&method, &path) else {
        return next.run(req).await;
    };
    let user = req
        .extensions()
        .get::<CurrentUser>()
        .and_then(|u| u.name.clone());
    let json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(is_json);
    let (req, asked) = if json {
        let (parts, body) = req.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, MAX_JSON_BODY).await else {
            return ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request too large".into(), None)
                .into_response();
        };
        let asked = serde_json::from_slice::<Value>(&bytes).ok();
        (Request::from_parts(parts, Body::from(bytes)), asked)
    } else {
        (req, None)
    };
    // The display: in the path, else the one being added
    let display = super::display_of_request(&path)
        .or_else(|| {
            path.strip_prefix("/api/displays/")
                .filter(|rest| !rest.contains('/'))
        })
        .map(str::to_string)
        .or_else(|| {
            asked
                .as_ref()
                .and_then(|a| a.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    let response = next.run(req).await;

    let mut entry = Entry::new(user.as_deref(), display.as_deref(), action);
    entry.details = asked.as_ref().map(history::redact);
    // An account changed or removed: which one
    if let Some(account) = path.strip_prefix("/api/admin/accounts/") {
        let mut details = entry.details.take().unwrap_or_else(|| json!({}));
        if let Some(map) = details.as_object_mut() {
            map.insert("account".into(), json!(account));
        }
        entry.details = Some(details);
    }
    entry.ok = response.status().is_success();
    if entry.ok {
        app.record(entry).await;
        return response;
    }
    // Why it failed, from the error answer when it is small (JSON); a bigger one is
    // passed on untouched, with only its status recorded
    let small = response.body().size_hint().upper().is_some_and(|n| n <= MAX_ERROR_BODY);
    let status = response.status();
    if !small {
        entry.error = Some(format!("HTTP {}", status.as_u16()));
        app.record(entry).await;
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_ERROR_BODY as usize).await.unwrap_or_default();
    entry.error = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
        .or_else(|| Some(format!("HTTP {}", status.as_u16())));
    app.record(entry).await;
    Response::from_parts(parts, Body::from(bytes))
}

#[derive(Deserialize)]
pub(super) struct Login {
    user: String,
    password: String,
    /// "Remember me": the session lasts 30 days, across browser and server restarts
    #[serde(default)]
    remember: bool,
}

fn wrong_login() -> Response {
    ApiError(
        StatusCode::UNAUTHORIZED,
        "wrong user name or password".into(),
        Some("login"),
    )
    .into_response()
}

/// Open a session (a cookie). Each attempt is counted before its password is
/// checked, per account and client: after a few wrong ones that client is refused
/// for a few minutes. Wrong passwords are slowed down, and only a few checks run
/// at once.
pub(super) async fn login(
    State(app): State<App>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    Json(b): Json<Login>,
) -> Response {
    // Not a possible name: refused at once, nothing counted or recorded
    if accounts::validate_name(&b.user).is_err() {
        tokio::time::sleep(Duration::from_secs(1)).await;
        return wrong_login();
    }
    let accounts = match app.accounts() {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    if accounts.is_empty() {
        return ApiError::bad_request("no accounts: this web interface needs no login")
            .into_response();
    }
    let exists = accounts.users.contains_key(&b.user);
    match app
        .sessions
        .begin_attempt(&b.user, &client.ip().to_string(), exists)
    {
        accounts::Attempt::Allowed => {}
        accounts::Attempt::LockedOut { first } => {
            if first {
                let mut entry =
                    Entry::new(Some(&b.user), None, "Login refused (too many wrong passwords)");
                entry.ok = false;
                app.record(entry).await;
            }
            return ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "too many wrong passwords: wait a few minutes".into(),
                Some("login"),
            )
            .into_response();
        }
    }
    let checked = {
        let Ok(_turn) = CHECKING.acquire().await else {
            return ApiError::internal(anyhow::anyhow!("password checks unavailable")).into_response();
        };
        let (accounts, user, password) = (accounts.clone(), b.user.clone(), b.password);
        tokio::task::spawn_blocking(move || accounts.check(&user, &password))
            .await
            .unwrap_or(false)
    };
    if !checked {
        let mut entry = Entry::new(Some(&b.user), None, "Login failed (wrong user name or password)");
        entry.ok = false;
        app.record(entry).await;
        // Guessing gets slow
        tokio::time::sleep(Duration::from_secs(1)).await;
        return wrong_login();
    }
    let token = app.sessions.open_session(&b.user, &accounts, b.remember).await;
    let mut entry = Entry::new(Some(&b.user), None, "Logged in");
    entry.details = b.remember.then(|| json!({ "remember": true }));
    app.record(entry).await;
    let mut response = Json(json!({ "ok": true, "user": b.user })).into_response();
    let cookie = accounts::set_cookie(Some(&token), b.remember, app.secure_cookie);
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

pub(super) async fn logout(State(app): State<App>, req: Request) -> Response {
    let token = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(accounts::token_in)
        .map(str::to_string);
    if let Some(t) = token {
        if let Some(user) = app.sessions.close_session(&t).await {
            app.record(Entry::new(Some(&user), None, "Logged out")).await;
        }
    }
    let mut response = Json(json!({ "ok": true })).into_response();
    if let Ok(cookie) = HeaderValue::from_str(&accounts::set_cookie(None, false, app.secure_cookie)) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

/// Whether accounts exist, who is logged in, and whether the first account may be
/// created (from another computer, with the setup code)
pub(super) async fn me(
    State(app): State<App>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    axum::Extension(user): axum::Extension<CurrentUser>,
) -> ApiResult {
    let accounts = app.accounts()?;
    Ok(Json(json!({
        "accounts": !accounts.is_empty(),
        "user": user.name,
        "admin": user.admin,
        "historyDays": app.web_settings().history_days,
        "canCreateFirst": accounts.is_empty(),
        "needsSetupCode": accounts.is_empty() && !is_local_request(client.ip(), &headers),
    })))
}

/// The admin panel: the web interface's settings, and the accounts (managed with
/// `emdx users`, listed here)
pub(super) async fn admin_settings(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<CurrentUser>,
) -> ApiResult {
    if !user.admin {
        return Err(not_admin());
    }
    let accounts: Vec<Value> = app
        .accounts()?
        .users
        .iter()
        .map(|(name, a)| json!({ "name": name, "admin": a.admin, "created": a.created }))
        .collect();
    let s = app.web_settings();
    Ok(Json(json!({
        "historyDays": s.history_days,
        "defaultHistoryDays": history::DEFAULT_DAYS,
        "maxHistoryDays": history::MAX_DAYS,
        "accounts": accounts,
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdminSettings {
    history_days: u32,
}

pub(super) async fn set_admin_settings(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<CurrentUser>,
    Json(b): Json<AdminSettings>,
) -> ApiResult {
    if !user.admin {
        return Err(not_admin());
    }
    let settings = WebSettings {
        history_days: b.history_days,
    };
    let path = WebSettings::path(&app.config_path);
    tokio::task::spawn_blocking(move || settings.save(&path))
        .await
        .map_err(ApiError::internal)?
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    ok(format!("The history is now kept {} days", b.history_days))
}

/// The first account's request
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FirstAccount {
    user: String,
    password: String,
    /// The code `emdx serve` printed when it started, needed from another computer
    #[serde(default)]
    setup_code: Option<String>,
}

/// Whether `given` is the setup code, whatever its letter case, spaces and dash
fn is_setup_code(given: &str, code: &str) -> bool {
    let plain = |s: &str| -> String {
        s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect()
    };
    same_secret(&plain(given), &plain(code))
}

/// From another computer, the first admin account takes the setup code: it can't be
/// claimed by whoever on the network opens the page first
fn setup_code_needed() -> ApiError {
    ApiError(
        StatusCode::FORBIDDEN,
        "wrong setup code: from another computer, the first account needs the code emdx serve \
         printed when it last started (see its log), or `emdx users add <name>` on its computer"
            .into(),
        Some("setup-code"),
    )
}

/// The first account, created from the page's invitation while none exists: an
/// admin, logged in at once. From another computer, only with the setup code; refused once any account
/// exists (more are added from the admin panel or with `emdx users`).
pub(super) async fn first_account(
    State(app): State<App>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    Json(b): Json<FirstAccount>,
) -> Response {
    let code_ok = b.setup_code.as_deref().is_some_and(|c| is_setup_code(c, &app.setup_code));
    if !is_local_request(client.ip(), &headers) && !code_ok {
        return setup_code_needed().into_response();
    }
    let path = accounts::path(&app.config_path);
    let (user, password) = (b.user.trim().to_string(), b.password);
    let created = {
        let Ok(_turn) = CHECKING.acquire().await else {
            return ApiError::internal(anyhow::anyhow!("password checks unavailable")).into_response();
        };
        let user = user.clone();
        tokio::task::spawn_blocking(move || {
            accounts::update(&path, |a| {
                if !a.is_empty() {
                    return Ok(None);
                }
                a.add(&user, &password, true)?;
                Ok(Some(a.clone()))
            })
        })
        .await
    };
    let accounts = match created {
        Ok(Ok(Some(a))) => a,
        Ok(Ok(None)) => {
            return ApiError(
                StatusCode::CONFLICT,
                "an account exists already: log in (more are added from the admin panel)".into(),
                Some("login"),
            )
            .into_response()
        }
        Ok(Err(e)) => return ApiError::bad_request(format!("{e:#}")).into_response(),
        Err(e) => return ApiError::internal(e).into_response(),
    };
    app.record(Entry::new(Some(&user), None, "Created the first account (admin)")).await;
    let token = app.sessions.open_session(&user, &accounts, false).await;
    app.record(Entry::new(Some(&user), None, "Logged in")).await;
    let mut response = Json(json!({ "ok": true, "user": user })).into_response();
    if let Ok(cookie) = HeaderValue::from_str(&accounts::set_cookie(Some(&token), false, app.secure_cookie)) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

#[derive(Deserialize)]
pub(super) struct NewAccount {
    user: String,
    password: String,
    #[serde(default)]
    admin: bool,
}

/// Change the accounts (admins only, see [`admin_only`]) under the file lock shared
/// with `emdx users`; the same rules: there is always an admin
async fn change_accounts(
    app: &App,
    change: impl FnOnce(&mut Accounts) -> anyhow::Result<()> + Send + 'static,
) -> Result<(), ApiError> {
    let path = accounts::path(&app.config_path);
    tokio::task::spawn_blocking(move || accounts::update(&path, change))
        .await
        .map_err(ApiError::internal)?
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))
}

pub(super) async fn add_account(State(app): State<App>, Json(b): Json<NewAccount>) -> ApiResult {
    let name = b.user.trim().to_string();
    let (user, password, admin) = (name.clone(), b.password, b.admin);
    // Without any account the page is open to all: the first one only comes from
    // the invitation, on this computer
    change_accounts(&app, move |a| {
        if a.is_empty() {
            anyhow::bail!("no account yet: create the first one (an admin) from the invitation, on the computer running emdx serve");
        }
        a.add(&user, &password, admin)
    })
    .await?;
    ok(format!("Added {name:?}"))
}

#[derive(Deserialize)]
pub(super) struct AccountChange {
    admin: Option<bool>,
    password: Option<String>,
}

/// Its role and/or a new password (which ends its open sessions)
pub(super) async fn edit_account(
    State(app): State<App>,
    Path(name): Path<String>,
    Json(b): Json<AccountChange>,
) -> ApiResult {
    let who = name.clone();
    change_accounts(&app, move |a| {
        if !a.users.contains_key(&who) {
            anyhow::bail!("no user named {who:?}");
        }
        if let Some(admin) = b.admin {
            a.set_admin(&who, admin)?;
        }
        if let Some(password) = &b.password {
            a.set_password(&who, password)?;
        }
        Ok(())
    })
    .await?;
    ok(format!("Changed {name:?}"))
}

/// Remove an account; never the last one from the page (that would switch the login
/// off for whoever reaches the page next): `emdx users remove` on the server can
pub(super) async fn remove_account(State(app): State<App>, Path(name): Path<String>) -> ApiResult {
    let who = name.clone();
    change_accounts(&app, move |a| {
        if a.users.len() == 1 && a.users.contains_key(&who) {
            anyhow::bail!(
                "the last account can't be removed from the web page (the page would be open \
                 to anyone): use `emdx users remove {who}` on the computer running emdx serve"
            );
        }
        a.remove(&who)
    })
    .await?;
    ok(format!("Removed {name:?}"))
}

fn not_admin() -> ApiError {
    ApiError(
        StatusCode::FORBIDDEN,
        "only an admin can do that".into(),
        Some("admin"),
    )
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    display: Option<String>,
    limit: Option<usize>,
}

/// The newest entries first (200 by default, at most 2000), for one display or all
pub(super) async fn history(
    State(app): State<App>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult {
    let limit = q.limit.unwrap_or(200).clamp(1, 2000);
    let path = history::path(&app.config_path);
    let display = q.display.filter(|d| !d.is_empty());
    let entries = tokio::task::spawn_blocking(move || history::read(&path, display.as_deref(), limit))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    Ok(Json(json!({ "entries": entries })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_users_only_work_with_the_saved_displays() {
        for (method, path) in [
            ("POST", "/api/displays"),
            ("PATCH", "/api/displays/lobby"),
            ("DELETE", "/api/displays/lobby"),
            ("POST", "/api/displays/lobby/default"),
            ("POST", "/api/displays/lobby/forget"),
            ("POST", "/api/displays/lobby/pairing-mode"),
            ("POST", "/api/displays/lobby/poe-plus-setup"),
            ("GET", "/api/discover"),
            ("GET", "/api/ble/scan"),
            ("POST", "/api/ble/provision"),
            ("GET", "/api/wifi"),
            ("GET", "/api/history"),
            ("GET", "/api/admin/settings"),
            ("POST", "/api/admin/accounts"),
        ] {
            assert!(admin_only(method, path), "{method} {path}");
        }
        for (method, path) in [
            ("GET", "/api/displays"),
            ("GET", "/api/displays/lobby/status"),
            ("PUT", "/api/displays/lobby/settings"),
            ("POST", "/api/displays/lobby/image"),
            ("POST", "/api/displays/lobby/slideshow"),
            ("POST", "/api/displays/lobby/schedule"),
            ("POST", "/api/displays/lobby/wake"),
            ("POST", "/api/displays/lobby/sleep"),
            ("POST", "/api/displays/lobby/identify"),
            ("POST", "/api/displays/lobby/thumbnail"),
            ("POST", "/api/displays/lobby/reset"),
            ("POST", "/api/displays/lobby/change-pin"),
            ("GET", "/api/me"),
            ("POST", "/api/logout"),
            ("GET", "/"),
        ] {
            assert!(!admin_only(method, path), "{method} {path}");
        }
    }

    #[test]
    fn json_content_types_are_recognised_regardless_of_case() {
        for ct in [
            "application/json",
            "Application/JSON",
            "application/json; charset=utf-8",
            "application/merge-patch+json",
            "APPLICATION/problem+JSON; charset=UTF-8",
        ] {
            assert!(is_json(ct), "{ct}");
        }
        for ct in ["text/plain", "multipart/form-data", "application/jsonx", ""] {
            assert!(!is_json(ct), "{ct}");
        }
    }

    #[test]
    fn cli_key_and_route_checks_are_exact() {
        assert!(same_secret("secret-key", "secret-key"));
        assert!(!same_secret("secret-key", "secret-kez"));
        assert!(!same_secret("secret-key", "secret"));
        assert!(is_cli_note("/api/displays/lobby/sent"));
        assert!(!is_cli_note("/api/displays//sent"));
        assert!(!is_cli_note("/api/displays/lobby/sent/image"));
        assert!(!is_cli_note("/api/other/sent"));
    }

    #[test]
    fn local_request_requires_direct_loopback() {
        let empty = axum::http::HeaderMap::new();
        assert!(is_local_request("127.0.0.1".parse().unwrap(), &empty));
        assert!(is_local_request("::1".parse().unwrap(), &empty));
        assert!(is_local_request("::ffff:127.0.0.1".parse().unwrap(), &empty));
        assert!(!is_local_request("192.0.2.1".parse().unwrap(), &empty));
        assert!(!is_local_request("2001:db8::1".parse().unwrap(), &empty));

        let mut forwarded = axum::http::HeaderMap::new();
        forwarded.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
        assert!(!is_local_request("127.0.0.1".parse().unwrap(), &forwarded));

        let mut rfc_forwarded = axum::http::HeaderMap::new();
        rfc_forwarded.insert(header::FORWARDED, HeaderValue::from_static("for=198.51.100.7"));
        assert!(!is_local_request("127.0.0.1".parse().unwrap(), &rfc_forwarded));
    }
}
