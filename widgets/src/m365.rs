//! Microsoft 365 for the Mail and Calendar pills, through Microsoft Graph.
//!
//! Sign-in uses the user's own Entra ID app registration: a public client
//! ("Mobile and desktop applications", redirect URI `http://localhost`) with
//! the delegated permissions `Mail.Read` and `Calendars.Read`.
//!
//! The usual way is the browser: OAuth 2.0 authorization code with PKCE, and
//! the answer caught on a one-off loopback port (RFC 8252). The device code
//! flow (show a code, enter it at microsoft.com/devicelogin) is kept as a
//! fallback, because many organisations block it with Conditional Access.
//!
//! The refresh token that comes back is encrypted for the current Windows
//! user with DPAPI and kept in `%APPDATA%\BetterTaskbar\m365-token.bin`, or
//! `m365-token-<n>.bin` for the accounts after the first. `widgets.json` holds
//! only the application id, the tenant and the signed-in account's name.
//!
//! Each process (dashboard, Mail pill, Calendar pill) redeems the refresh token
//! for its own short-lived access token and keeps that in memory only. Tokens
//! never appear in errors or in the log.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::M365Cfg;
use crate::ical::Event;
use crate::imap::Unread;

/// The `provider` value that selects Microsoft 365 for Mail or Calendar.
pub const PROVIDER: &str = "m365";
/// `openid profile` only give the account name for the dashboard.
const SCOPES: &str = "openid profile offline_access Mail.Read Calendars.Read";
const GRAPH: &str = "https://graph.microsoft.com/v1.0/";
const MAX_SUBJECTS: usize = 30;
/// Calendar pages of 100 events; 14 days rarely need a second one.
const MAX_PAGES: usize = 10;
const NOT_SIGNED_IN: &str =
    "not signed in to Microsoft 365, sign in on the Mail or Calendar page of the dashboard";
const SIGN_IN_EXPIRED: &str =
    "Microsoft 365 sign-in expired or was revoked, sign in again in the dashboard";

/// One of the accounts in the settings. Its number picks the token file, so
/// signing out of one account leaves the others alone.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub id: u8,
    pub cfg: M365Cfg,
}

/// Whether both name the same person, signed in through the same app. Only
/// an address tells: two people can share a display name, and must not end up
/// in one account.
pub fn same_sign_in(a: &M365Cfg, b: &M365Cfg) -> bool {
    let person = |c: &M365Cfg| {
        let (client_id, tenant, account) = key(c);
        (client_id, tenant, account.to_lowercase())
    };
    a.signed_in() && a.account.contains('@') && person(a) == person(b)
}

pub fn is_m365(provider: &str) -> bool {
    provider.trim().eq_ignore_ascii_case(PROVIDER)
}

/// An application (client) id as Entra shows it: a GUID.
pub fn valid_client_id(id: &str) -> bool {
    let id = id.trim();
    id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// `organizations`, `common`, a tenant GUID or a domain such as
/// `contoso.onmicrosoft.com`. It becomes part of the sign-in URL, so nothing
/// that could change the URL's path or host is allowed.
pub fn valid_tenant(tenant: &str) -> bool {
    let tenant = tenant.trim();
    !tenant.is_empty()
        && tenant.len() <= 100
        && !tenant.starts_with('.')
        && tenant
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

fn ensure_valid(cfg: &M365Cfg) -> Result<(), String> {
    if !valid_client_id(&cfg.client_id) {
        return Err("Microsoft 365 application id is not a GUID".into());
    }
    if !valid_tenant(&cfg.tenant) {
        return Err("Microsoft 365 tenant is not a domain, GUID or \"organizations\"".into());
    }
    Ok(())
}

fn login_url(cfg: &M365Cfg, what: &str) -> String {
    format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/{what}",
        cfg.tenant.trim()
    )
}

// ---------------------------------------------------------------- sign-in

/// What the user must do to finish signing in.
#[derive(Clone, Debug)]
pub struct Prompt {
    pub user_code: String,
    pub verification_uri: String,
}

/// A started sign-in, to hand to [`finish_sign_in`].
pub struct Pending {
    cfg: M365Cfg,
    device_code: String,
    interval: u64,
    deadline: Instant,
}

#[derive(Deserialize)]
struct DeviceCodeReply {
    device_code: Option<String>,
    user_code: Option<String>,
    verification_uri: Option<String>,
    expires_in: Option<u64>,
    interval: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    id_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Ask Microsoft for a device code. Returns the code to show the user.
pub fn start_sign_in(cfg: &M365Cfg) -> Result<(Prompt, Pending), String> {
    ensure_valid(cfg)?;
    let (status, body) = post_form(
        &login_url(cfg, "devicecode"),
        &[("client_id", cfg.client_id.trim()), ("scope", SCOPES)],
    )?;
    let reply: DeviceCodeReply = serde_json::from_str(&body)
        .map_err(|_| format!("sign-in: HTTP {status}, unreadable reply"))?;
    match (reply.device_code, reply.user_code, reply.verification_uri) {
        (Some(device_code), Some(user_code), Some(uri))
            if status == 200 && uri.starts_with("https://") =>
        {
            Ok((
                Prompt {
                    user_code,
                    verification_uri: uri,
                },
                Pending {
                    cfg: cfg.clone(),
                    device_code,
                    interval: reply.interval.unwrap_or(5).clamp(1, 60),
                    deadline: Instant::now()
                        + Duration::from_secs(reply.expires_in.unwrap_or(900).min(3600)),
                },
            ))
        }
        _ => Err(oauth_error(
            "sign-in",
            status,
            reply.error.as_deref(),
            reply.error_description.as_deref(),
        )),
    }
}

/// Wait for the user to enter the code and prepare a sign-in for the caller
/// to save. Stops early when `cancel` is set.
pub fn finish_sign_in(pending: Pending, cancel: &AtomicBool) -> Result<CompletedSignIn, String> {
    let mut interval = pending.interval;
    loop {
        let wake = Instant::now() + Duration::from_secs(interval);
        while Instant::now() < wake {
            if cancel.load(Ordering::SeqCst) {
                return Err("sign-in cancelled".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        if Instant::now() >= pending.deadline {
            return Err("the sign-in code expired, start again".into());
        }
        // A dropped packet is not a declined sign-in: retry until the
        // code expires or the user cancels, like authorization_pending.
        let (status, body) = match post_form(
            &login_url(&pending.cfg, "token"),
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", pending.cfg.client_id.trim()),
                ("device_code", &pending.device_code),
            ],
        ) {
            Ok(reply) => reply,
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err("sign-in cancelled".into());
                }
                crate::log::line("m365", &format!("device-code poll failed, retrying: {e}"));
                continue;
            }
        };
        let reply: TokenReply = serde_json::from_str(&body)
            .map_err(|_| format!("sign-in: HTTP {status}, unreadable reply"))?;
        if status == 200 {
            return keep_sign_in(&pending.cfg, reply, cancel);
        }
        match reply.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval = (interval + 5).min(60),
            Some("authorization_declined") => return Err("sign-in was declined".into()),
            Some("expired_token" | "code_expired") => {
                return Err("the sign-in code expired, start again".into())
            }
            error => {
                return Err(oauth_error(
                    "sign-in",
                    status,
                    error,
                    reply.error_description.as_deref(),
                ))
            }
        }
    }
}

pub struct CompletedSignIn {
    stored: Stored,
    access: Cached,
}

impl CompletedSignIn {
    pub fn account(&self) -> &str {
        &self.stored.account
    }

    /// Save as account `id`, together with the settings that name it.
    pub fn save(
        self,
        id: u8,
        write_settings: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut cache = ACCESS.lock().unwrap();
        store::save(id, &self.stored, write_settings)?;
        cache.insert(id, self.access);
        Ok(())
    }
}

/// Prepare the sign-in for the dashboard to save once the target is checked.
fn keep_sign_in(
    cfg: &M365Cfg,
    reply: TokenReply,
    cancel: &AtomicBool,
) -> Result<CompletedSignIn, String> {
    let (Some(access), Some(refresh)) = (reply.access_token, reply.refresh_token) else {
        return Err(
            "Microsoft returned no refresh token; the app must allow offline_access".into(),
        );
    };
    if cancel.load(Ordering::SeqCst) {
        return Err("sign-in cancelled".into());
    }
    let account = reply
        .id_token
        .as_deref()
        .and_then(account_from_id_token)
        .unwrap_or_else(|| "Microsoft 365".into());
    let signed_in = M365Cfg {
        account: account.clone(),
        ..cfg.clone()
    };
    Ok(CompletedSignIn {
        stored: Stored::new(&signed_in, refresh),
        access: cached_access(&signed_in, access, reply.expires_in),
    })
}

/// A browser sign-in waiting for Microsoft to redirect back to this PC.
pub struct BrowserSignIn {
    cfg: M365Cfg,
    /// 127.0.0.1 and, when it can be had, [::1] on the same port: browsers
    /// may resolve `localhost` to either.
    listeners: Vec<std::net::TcpListener>,
    redirect_uri: String,
    verifier: String,
    state: String,
    /// The page to open in the browser.
    pub url: String,
}

/// How long the browser has to come back.
const BROWSER_TIMEOUT: Duration = Duration::from_secs(300);

/// Prepare a browser sign-in: a loopback port, a PKCE pair and the
/// authorize URL to open.
pub fn start_browser_sign_in(cfg: &M365Cfg) -> Result<BrowserSignIn, String> {
    use std::net::TcpListener;
    ensure_valid(cfg)?;
    let v4 = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot open a local port for the sign-in: {e}"))?;
    let port = v4.local_addr().map_err(|e| e.to_string())?.port();
    let mut listeners = vec![v4];
    if let Ok(v6) = TcpListener::bind(("::1", port)) {
        listeners.push(v6);
    }
    for l in &listeners {
        l.set_nonblocking(true).map_err(|e| e.to_string())?;
    }
    let verifier = random_token(32)?;
    let state = random_token(16)?;
    let redirect_uri = format!("http://localhost:{port}");
    let url = format!(
        "{}?{}",
        login_url(cfg, "authorize"),
        query(&[
            ("client_id", cfg.client_id.trim()),
            ("response_type", "code"),
            ("redirect_uri", &redirect_uri),
            ("response_mode", "query"),
            ("scope", SCOPES),
            ("state", &state),
            ("code_challenge", &pkce_challenge(&verifier)?),
            ("code_challenge_method", "S256"),
            ("prompt", "select_account"),
        ])
    );
    Ok(BrowserSignIn {
        cfg: cfg.clone(),
        listeners,
        redirect_uri,
        verifier,
        state,
        url,
    })
}

/// Wait for the browser to come back with a code and redeem it to prepare
/// a sign-in for the caller to save.
pub fn finish_browser_sign_in(
    s: BrowserSignIn,
    cancel: &AtomicBool,
) -> Result<CompletedSignIn, String> {
    let deadline = Instant::now() + BROWSER_TIMEOUT;
    let code = loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("sign-in cancelled".into());
        }
        if Instant::now() >= deadline {
            return Err("the browser did not come back within 5 minutes, start again".into());
        }
        let stream = s.listeners.iter().find_map(|l| l.accept().ok());
        let Some((stream, _)) = stream else {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        match answer_redirect(stream, &s.state) {
            Redirect::Code(code) => break code,
            Redirect::Failed(e) => return Err(e),
            // A favicon or a stray request: keep waiting.
            Redirect::Other => {}
        }
    };
    let (status, body) = post_form(
        &login_url(&s.cfg, "token"),
        &[
            ("grant_type", "authorization_code"),
            ("client_id", s.cfg.client_id.trim()),
            ("code", &code),
            ("redirect_uri", &s.redirect_uri),
            ("code_verifier", &s.verifier),
            ("scope", SCOPES),
        ],
    )?;
    let reply: TokenReply = serde_json::from_str(&body)
        .map_err(|_| format!("sign-in: HTTP {status}, unreadable reply"))?;
    if status == 200 {
        keep_sign_in(&s.cfg, reply, cancel)
    } else {
        Err(oauth_error(
            "sign-in",
            status,
            reply.error.as_deref(),
            reply.error_description.as_deref(),
        ))
    }
}

#[derive(PartialEq)]
enum Redirect {
    Code(String),
    Failed(String),
    Other,
}

impl std::fmt::Debug for Redirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Code(_) => "Code([redacted])",
            Self::Failed(_) => "Failed([redacted])",
            Self::Other => "Other",
        })
    }
}

/// Read one HTTP request from the browser, answer it with a short page, and
/// say what it carried.
fn answer_redirect(mut stream: std::net::TcpStream, state: &str) -> Redirect {
    use std::io::{Read, Write};
    let _ = stream.set_nonblocking(false);
    // One request gets 5 s in all, so a client that trickles bytes cannot
    // hold the sign-in past its own deadline.
    let until = Instant::now() + Duration::from_secs(5);
    let mut request = Vec::new();
    let mut buf = [0u8; 2048];
    while request.len() < 16 * 1024 && !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    let line = String::from_utf8_lossy(&request);
    let line = line.lines().next().unwrap_or_default();
    let outcome = read_redirect(line, state);
    let (status, text) = match &outcome {
        Redirect::Code(_) => (
            "200 OK",
            crate::i18n::tr(
                "The browser step is complete. Return to the BetterTaskbar dashboard to see the result.",
            ),
        ),
        Redirect::Failed(_) => (
            "200 OK",
            crate::i18n::tr(
                "Microsoft 365 sign-in failed. See the BetterTaskbar dashboard for details.",
            ),
        ),
        Redirect::Other => ("404 Not Found", ""),
    };
    let page = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>BetterTaskbar</title>\
         <p style=\"font:16px system-ui;margin:3em\">{text}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\nCache-Control: no-store\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.flush();
    outcome
}

/// `GET /?code=…&state=… HTTP/1.1` → the code, if the state is ours.
fn read_redirect(request_line: &str, state: &str) -> Redirect {
    let mut parts = request_line.split(' ');
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Redirect::Other;
    };
    let Some(q) = target.strip_prefix("/?") else {
        return Redirect::Other;
    };
    let pairs: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(q.as_bytes())
            .into_owned()
            .collect();
    if !pairs.contains_key("code") && !pairs.contains_key("error") {
        return Redirect::Other;
    }
    // Without our state it could be any page or program poking the port: it
    // must neither sign in nor end the real sign-in, so keep waiting.
    if pairs.get("state").map(String::as_str) != Some(state) {
        return Redirect::Other;
    }
    if let Some(error) = pairs.get("error") {
        return Redirect::Failed(oauth_error(
            "sign-in",
            400,
            Some(error),
            pairs.get("error_description").map(String::as_str),
        ));
    }
    match pairs.get("code") {
        Some(code) if !code.is_empty() => Redirect::Code(code.clone()),
        _ => Redirect::Failed("sign-in answer had no code".into()),
    }
}

/// `bytes` random bytes from the system RNG, base64url without padding.
fn random_token(bytes: usize) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    let mut buf = vec![0u8; bytes];
    unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| format!("no random numbers for the sign-in: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf))
}

/// The S256 PKCE challenge: base64url(SHA-256(verifier)).
fn pkce_challenge(verifier: &str) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    let mut digest = [0u8; 32];
    unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            None,
            verifier.as_bytes(),
            &mut digest,
        )
    }
    .ok()
    .map_err(|e| format!("cannot hash the sign-in challenge: {e}"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest))
}

/// Forget account `id`'s stored refresh token and this process's access token.
pub fn sign_out(id: u8) -> Result<(), String> {
    let mut access = ACCESS.lock().unwrap();
    store::delete(id)?;
    access.remove(&id);
    Ok(())
}

/// The account name from an ID token, which comes straight from Microsoft
/// over TLS. For display, and to recognise an account that is already signed
/// in (see `same_sign_in`). It never gives access to anything.
fn account_from_id_token(jwt: &str) -> Option<String> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    ["preferred_username", "email", "upn", "name"]
        .iter()
        .filter_map(|k| claims[k].as_str())
        .map(|s| s.trim().replace(['\r', '\n'], ""))
        .find(|s| !s.is_empty())
}

/// "sign-in: AADSTS7000218: …" with a hint for the mistakes Entra reports
/// most often while an app registration is being set up.
fn oauth_error(what: &str, status: u16, error: Option<&str>, description: Option<&str>) -> String {
    let description = description
        .and_then(|d| d.lines().next())
        .unwrap_or_default()
        .trim();
    let hint = if description.contains("AADSTS7000218") {
        " (turn on \"Allow public client flows\" in the app registration)"
    } else if description.contains("AADSTS700016") {
        " (no app with this application id in that tenant)"
    } else if description.contains("AADSTS65001") || description.contains("AADSTS90094") {
        " (an administrator must grant consent to the app)"
    } else if description.contains("AADSTS50011") {
        " (add http://localhost as a \"Mobile and desktop applications\" redirect URI)"
    } else if description.contains("AADSTS53003") {
        " (blocked by a Conditional Access policy; try the other sign-in method)"
    } else {
        ""
    };
    let detail: String = if description.is_empty() {
        error.unwrap_or("no details").to_owned()
    } else {
        description.chars().take(200).collect()
    };
    format!("{what}: HTTP {status}, {detail}{hint}")
}

// ---------------------------------------------------------------- tokens

struct Cached {
    key: Key,
    token: String,
    until: Instant,
}

/// Access tokens by account number.
static ACCESS: Mutex<BTreeMap<u8, Cached>> = Mutex::new(BTreeMap::new());
/// Held across load + redeem + save in [`access_token`], so two threads
/// never redeem the same rotating refresh token at once.
static REFRESH: Mutex<()> = Mutex::new(());

/// App, tenant and account. The account is in it so that a pill whose
/// settings name another account never uses a token cached or stored for
/// the previous one, even before that token expires.
type Key = (String, String, String);

fn key(cfg: &M365Cfg) -> Key {
    (
        cfg.client_id.trim().to_ascii_lowercase(),
        cfg.tenant.trim().to_ascii_lowercase(),
        cfg.account.trim().to_owned(),
    )
}

fn cached_access(cfg: &M365Cfg, token: String, expires_in: Option<u64>) -> Cached {
    Cached {
        key: key(cfg),
        token,
        until: Instant::now() + Duration::from_secs(expires_in.unwrap_or(3600)),
    }
}

fn forget(account: &Account) {
    let mut access = ACCESS.lock().unwrap();
    if access
        .get(&account.id)
        .is_some_and(|c| c.key == key(&account.cfg))
    {
        access.remove(&account.id);
    }
}

/// A valid access token: the cached one, or a new one for the stored
/// refresh token.
///
/// Refreshes are serialized in this process: Mail and Calendar poll on
/// separate threads, and Entra rotates the refresh token on every
/// redemption, so two concurrent redemptions of the same token would
/// invalidate each other. If another process rotated the token first and
/// this one gets `invalid_grant`, the stored token is reloaded and the
/// refresh retried once before giving up.
fn access_token(account: &Account) -> Result<String, String> {
    let Account { id, cfg } = account;
    ensure_valid(cfg)?;
    if let Some(cached) = cached_token(account) {
        return Ok(cached);
    }
    let _refresh = REFRESH.lock().unwrap();
    // Another thread may have refreshed while this one waited.
    if let Some(cached) = cached_token(account) {
        return Ok(cached);
    }
    let mut first: Option<Stored> = None;
    for attempt in 0..2 {
        let stored = store::load(*id)?
            .filter(|s| s.matches(cfg))
            .ok_or_else(|| NOT_SIGNED_IN.to_owned())?;
        if attempt == 1
            && first
                .as_ref()
                .is_some_and(|f| f.refresh_token == stored.refresh_token)
        {
            // The stored token did not change, so the retry would fail the
            // same way: the sign-in really is gone.
            return Err(SIGN_IN_EXPIRED.into());
        }
        let (status, reply) = redeem_refresh(cfg, &stored)?;
        match reply.access_token {
            Some(access) if status == 200 => {
                let mut cache = ACCESS.lock().unwrap();
                match store::replace(account, &stored, reply.refresh_token.as_deref()) {
                    Ok(false) => return Err(NOT_SIGNED_IN.into()),
                    Ok(true) => {}
                    Err(e) => crate::log::line("m365", &e),
                }
                cache.insert(*id, cached_access(cfg, access.clone(), reply.expires_in));
                return Ok(access);
            }
            _ if reply.error.as_deref() == Some("invalid_grant") => {
                first = Some(stored);
                if attempt == 1 {
                    return Err(SIGN_IN_EXPIRED.into());
                }
            }
            _ => {
                return Err(oauth_error(
                    "token refresh",
                    status,
                    reply.error.as_deref(),
                    reply.error_description.as_deref(),
                ));
            }
        }
    }
    Err(SIGN_IN_EXPIRED.into())
}

fn cached_token(account: &Account) -> Option<String> {
    ACCESS.lock().unwrap().get(&account.id).and_then(|cached| {
        (cached.key == key(&account.cfg) && cached.until > Instant::now() + Duration::from_secs(60))
            .then(|| cached.token.clone())
    })
}

fn redeem_refresh(cfg: &M365Cfg, stored: &Stored) -> Result<(u16, TokenReply), String> {
    let (status, body) = post_form(
        &login_url(cfg, "token"),
        &[
            ("grant_type", "refresh_token"),
            ("client_id", cfg.client_id.trim()),
            ("refresh_token", &stored.refresh_token),
            ("scope", SCOPES),
        ],
    )?;
    let reply: TokenReply = serde_json::from_str(&body)
        .map_err(|_| format!("token refresh: HTTP {status}, unreadable reply"))?;
    Ok((status, reply))
}

fn post_form(url: &str, form: &[(&str, &str)]) -> Result<(u16, String), String> {
    let mut response = crate::http::api_agent()
        .post(url)
        .header("User-Agent", crate::http::USER_AGENT)
        .send_form(form.iter().copied())
        .map_err(|e| format!("cannot reach Microsoft sign-in: {e}"))?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!("Microsoft sign-in: HTTP {status}"));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("reading the sign-in reply failed: {e}"))?;
    Ok((status, body))
}

// ---------------------------------------------------------------- Graph

fn graph(account: &Account, what: &str, url: &str, prefer: Option<&str>) -> Result<Value, String> {
    for attempt in 0..2 {
        let token = access_token(account)?;
        let mut request = crate::http::api_agent()
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .header("User-Agent", crate::http::USER_AGENT);
        if let Some(prefer) = prefer {
            request = request.header("Prefer", prefer);
        }
        let mut response = request
            .call()
            .map_err(|e| format!("{what}: cannot reach Microsoft Graph: {e}"))?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            return Err(format!("{what}: HTTP {status}"));
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| format!("{what}: reading the reply failed: {e}"))?;
        match status {
            200 => {
                return serde_json::from_str(&body)
                    .map_err(|e| format!("{what}: unreadable reply: {e}"))
            }
            // A token revoked or expired early: get a new one, once.
            401 if attempt == 0 => forget(account),
            _ => return Err(graph_error(what, status, &body)),
        }
    }
    Err(format!("{what}: HTTP 401, {SIGN_IN_EXPIRED}"))
}

fn graph_error(what: &str, status: u16, body: &str) -> String {
    let message: String = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect();
    let hint = match status {
        401 => SIGN_IN_EXPIRED,
        403 => "the app needs Mail.Read and Calendars.Read, with consent",
        _ => "",
    };
    match (message.is_empty(), hint.is_empty()) {
        (true, true) => format!("{what}: HTTP {status}"),
        (true, false) => format!("{what}: HTTP {status}, {hint}"),
        (false, true) => format!("{what}: HTTP {status}, {message}"),
        (false, false) => format!("{what}: HTTP {status}, {message} ({hint})"),
    }
}

/// `GRAPH` + `path` + a query with every value percent-encoded. OData's
/// `$` in the keys stays as it is.
fn graph_url(path: &str, pairs: &[(&str, &str)]) -> String {
    format!("{GRAPH}{path}?{}", query(pairs))
}

/// `k=v&k=v` with every value percent-encoded; keys are written as given.
fn query(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        for b in v.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~,".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

// ---------------------------------------------------------------- mail

/// Unread mail in the inbox: the count, and the newest subjects.
pub fn unread(account: &Account) -> Result<Unread, String> {
    let folder = graph(
        account,
        "inbox",
        &graph_url("me/mailFolders/inbox", &[("$select", "unreadItemCount")]),
        None,
    )?;
    let count = unread_count(&folder)?;
    if count == 0 {
        return Ok(Unread {
            count: 0,
            subjects: Vec::new(),
        });
    }
    // Graph wants an $orderby property to lead the $filter too.
    let messages = graph(
        account,
        "unread mail",
        &graph_url(
            "me/mailFolders/inbox/messages",
            &[
                (
                    "$filter",
                    "receivedDateTime ge 1900-01-01T00:00:00Z and isRead eq false",
                ),
                ("$orderby", "receivedDateTime desc"),
                ("$select", "subject,from"),
                ("$top", &MAX_SUBJECTS.to_string()),
            ],
        ),
        None,
    )?;
    parse_unread(count, &messages)
}

fn unread_count(folder: &Value) -> Result<usize, String> {
    folder["unreadItemCount"]
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| "inbox: missing or invalid unreadItemCount".into())
}

fn items<'a>(reply: &'a Value, what: &str) -> Result<&'a [Value], String> {
    reply["value"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{what}: missing or invalid value array"))
}

fn parse_unread(count: usize, messages: &Value) -> Result<Unread, String> {
    let one_line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let subjects: Vec<String> = items(messages, "unread mail")?
        .iter()
        .take(MAX_SUBJECTS)
        .map(|m| {
            let sender = &m["from"]["emailAddress"];
            [&m["subject"], &sender["name"], &sender["address"]]
                .into_iter()
                .filter_map(Value::as_str)
                .map(one_line)
                .find(|s| !s.is_empty())
                .unwrap_or_else(|| "(no subject)".into())
        })
        .collect();
    Ok(Unread {
        count: count.max(subjects.len()),
        subjects,
    })
}

// ---------------------------------------------------------------- calendar

/// Timed events in the default calendar that overlap `from`..`until`, sorted
/// by start. All-day and cancelled events are left out, as with CalDAV.
pub fn events(
    account: &Account,
    from: DateTime<Local>,
    until: DateTime<Local>,
) -> Result<Vec<Event>, String> {
    let stamp = |t: DateTime<Local>| {
        t.with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let mut url = graph_url(
        "me/calendarView",
        &[
            ("startDateTime", &stamp(from)),
            ("endDateTime", &stamp(until)),
            ("$select", "subject,start,end,isAllDay,isCancelled"),
            ("$orderby", "start/dateTime"),
            ("$top", "100"),
        ],
    );
    let mut all = Vec::new();
    for _ in 0..MAX_PAGES {
        let page = graph(account, "calendar", &url, Some("outlook.timezone=\"UTC\""))?;
        let (mut events, next) = parse_events(&page)?;
        all.append(&mut events);
        // The token goes only to Graph itself.
        match next {
            Some(next) if next.starts_with(GRAPH) => url = next,
            _ => break,
        }
    }
    all.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.summary.cmp(&b.summary))
    });
    Ok(all)
}

fn parse_events(page: &Value) -> Result<(Vec<Event>, Option<String>), String> {
    let time = |v: &Value| -> Result<Option<DateTime<Local>>, String> {
        // Graph is asked for UTC, but may send a named zone.
        let zone = v["timeZone"].as_str().unwrap_or("UTC");
        let zone = if ["UTC", "Etc/UTC", "tzone://Microsoft/Utc"]
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(zone))
        {
            chrono_tz::UTC
        } else {
            zone.parse::<chrono_tz::Tz>()
                .map_err(|_| format!("calendar: unknown time zone {zone}"))?
        };
        Ok(v["dateTime"]
            .as_str()
            .and_then(|text| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").ok())
            .and_then(|naive| naive.and_local_timezone(zone).earliest())
            .map(|date| date.with_timezone(&Local)))
    };
    let mut events = Vec::new();
    for e in items(page, "calendar")?
        .iter()
        .filter(|e| e["isAllDay"] != true && e["isCancelled"] != true)
    {
        let (Some(start), Some(end)) = (time(&e["start"])?, time(&e["end"])?) else {
            continue;
        };
        let summary = e["subject"].as_str().unwrap_or_default().trim();
        events.push(Event {
            summary: if summary.is_empty() {
                "(busy)".into()
            } else {
                summary.split_whitespace().collect::<Vec<_>>().join(" ")
            },
            start,
            end,
        });
    }
    let next = page["@odata.nextLink"].as_str().map(str::to_owned);
    Ok((events, next))
}

// ---------------------------------------------------------------- storage

#[derive(Serialize, Deserialize, PartialEq)]
struct Stored {
    client_id: String,
    tenant: String,
    account: String,
    refresh_token: String,
}

impl std::fmt::Debug for Stored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stored")
            .field("client_id", &self.client_id)
            .field("tenant", &self.tenant)
            .field("account", &self.account)
            .field("refresh_token", &"[redacted]")
            .finish()
    }
}

impl Stored {
    fn new(cfg: &M365Cfg, refresh_token: String) -> Self {
        let (client_id, tenant, account) = key(cfg);
        Self {
            client_id,
            tenant,
            account,
            refresh_token,
        }
    }
    /// A token belongs to one app registration, tenant and account; after
    /// any of them changes, the user must sign in again.
    fn matches(&self, cfg: &M365Cfg) -> bool {
        (
            self.client_id.clone(),
            self.tenant.clone(),
            self.account.clone(),
        ) == key(cfg)
    }
}

mod store {
    use super::Stored;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    /// Each account has its own file. The first keeps the name from when
    /// there was only one.
    fn path(id: u8) -> PathBuf {
        crate::config::dir().join(match id {
            0 => "m365-token.bin".to_owned(),
            _ => format!("m365-token-{id}.bin"),
        })
    }

    pub fn save(
        id: u8,
        stored: &Stored,
        write_settings: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        save_with_settings(&path(id), stored, write_settings)
    }

    fn save_with_settings(
        path: &Path,
        stored: &Stored,
        write_settings: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        // Keep other token writers out until the settings write or rollback finishes.
        let _lock = lock(path)?;
        let previous = match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(format!(
                    "cannot read the previous Microsoft 365 sign-in: {e}"
                ))
            }
        };
        save_unlocked(path, stored)?;
        if let Err(error) = write_settings() {
            let restored = match previous {
                Some(bytes) => write_sealed(path, &bytes),
                None => std::fs::remove_file(path).map_err(|e| e.to_string()),
            };
            return Err(match restored {
                Ok(()) => error,
                Err(restore) => format!(
                    "{error}. Could not restore the previous Microsoft 365 sign-in: {restore}"
                ),
            });
        }
        Ok(())
    }

    fn lock(path: &Path) -> Result<std::fs::File, String> {
        let lock_path = path.with_extension("lock");
        if let Some(dir) = lock_path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create the sign-in folder: {e}"))?;
        }
        // Keep the file in place. Windows releases the exclusive handle on exit.
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(&lock_path)
            {
                Ok(file) => return Ok(file),
                Err(e) if e.raw_os_error() == Some(32) && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("cannot lock the Microsoft 365 sign-in: {e}")),
            }
        }
    }

    fn save_unlocked(path: &Path, stored: &Stored) -> Result<(), String> {
        let json = serde_json::to_vec(stored).map_err(|e| e.to_string())?;
        let sealed = super::dpapi::protect(&json)?;
        write_sealed(path, &sealed)
    }

    fn write_sealed(path: &Path, sealed: &[u8]) -> Result<(), String> {
        // Write aside and rename, so a reader in another process never sees
        // half a file. Each save has its own temporary file, also between
        // threads of one process.
        static SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SAVES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = path.with_extension(format!("tmp{}-{n}", std::process::id()));
        std::fs::write(&temp, sealed)
            .and_then(|_| std::fs::rename(&temp, path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&temp);
                format!("cannot save the Microsoft 365 sign-in: {e}")
            })
    }

    /// Save `new` only if the file still holds `old`: a refresh that
    /// finishes after a sign-out or a new sign-in must not bring the old
    /// account back.
    pub fn replace(
        account: &super::Account,
        old: &Stored,
        refresh: Option<&str>,
    ) -> Result<bool, String> {
        replace_at(&path(account.id), &account.cfg, old, refresh)
    }

    fn replace_at(
        path: &Path,
        cfg: &super::M365Cfg,
        old: &Stored,
        refresh: Option<&str>,
    ) -> Result<bool, String> {
        let _lock = lock(path)?;
        let Some(current) = load_at(path)?.filter(|s| s.matches(cfg)) else {
            return Ok(false);
        };
        // A rotation for the same account is fine, but keep the token already on disk.
        if current == *old {
            if let Some(refresh) = refresh.filter(|r| *r != old.refresh_token) {
                save_unlocked(path, &Stored::new(cfg, refresh.into()))?;
            }
        }
        Ok(true)
    }

    pub fn load(id: u8) -> Result<Option<Stored>, String> {
        load_at(&path(id))
    }

    fn load_at(path: &Path) -> Result<Option<Stored>, String> {
        let sealed = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot read the Microsoft 365 sign-in: {e}")),
        };
        // Sealed by another Windows user or a damaged file: sign in again.
        Ok(super::dpapi::unprotect(&sealed)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok()))
    }

    #[test]
    fn failed_settings_write_restores_previous_token_bytes_or_absence() {
        let dir = std::env::temp_dir().join(format!(
            "BetterTaskbar-m365-rollback-{}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("token.bin");
        let new = Stored::new(&super::M365Cfg::default(), "new".into());
        for previous in [None, Some(b"previous sealed bytes".as_slice())] {
            if let Some(bytes) = previous {
                std::fs::write(&path, bytes).unwrap();
            }
            let blocked_settings = dir.join("missing-parent").join("widgets.json");
            let result = save_with_settings(&path, &new, || {
                assert_eq!(load_at(&path).unwrap().as_ref(), Some(&new));
                std::fs::write(&blocked_settings, "{}").map_err(|_| "settings write failed".into())
            });
            assert_eq!(result, Err("settings write failed".into()));
            match previous {
                Some(bytes) => assert_eq!(std::fs::read(&path).unwrap(), bytes),
                None => assert_eq!(
                    std::fs::read(&path).unwrap_err().kind(),
                    std::io::ErrorKind::NotFound
                ),
            }
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(dir.join("token.lock")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn replace_checks_the_current_sign_in() {
        let dir =
            std::env::temp_dir().join(format!("BetterTaskbar-m365-test-{}", std::process::id()));
        let path = dir.join("token.bin");
        let mut cfg = super::M365Cfg {
            account: "first".into(),
            ..Default::default()
        };
        let old = Stored::new(&cfg, "old".into());
        let result = (|| {
            assert!(!replace_at(&path, &cfg, &old, Some("new"))?);
            save_unlocked(&path, &old)?;
            assert!(replace_at(&path, &cfg, &old, Some("new"))?);
            assert!(replace_at(&path, &cfg, &old, Some("stale"))?);
            assert_eq!(load_at(&path)?, Some(Stored::new(&cfg, "new".into())));
            let original = cfg.clone();
            cfg.account = "second".into();
            save_unlocked(&path, &Stored::new(&cfg, "other".into()))?;
            assert!(!replace_at(&path, &original, &old, None)?);
            assert_eq!(load_at(&path)?, Some(Stored::new(&cfg, "other".into())));
            Ok::<_, String>(())
        })();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(dir.join("token.lock")).unwrap();
        std::fs::remove_dir(dir).unwrap();
        result.unwrap();
    }

    #[test]
    fn every_account_has_its_own_token_file() {
        assert!(path(0).ends_with("m365-token.bin"));
        let mut names: Vec<_> = (0..crate::config::M365_ACCOUNTS)
            .flat_map(|id| [path(id), path(id).with_extension("lock")])
            .collect();
        names.sort();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    pub fn delete(id: u8) -> Result<(), String> {
        let path = path(id);
        let _lock = lock(&path)?;
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("cannot remove the Microsoft 365 sign-in: {e}")),
        }
    }
}

/// DPAPI for the current Windows user: only this user on this PC can decrypt.
mod dpapi {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// Ties the data to this program, so another DPAPI caller cannot open
    /// the file by accident.
    const ENTROPY: &[u8] = b"BetterTaskbar Microsoft 365 sign-in";

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        unsafe {
            let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(Some(HLOCAL(out.pbData as _)));
            bytes
        }
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
        .map_err(|e| format!("cannot encrypt the Microsoft 365 sign-in: {e}"))?;
        Ok(take(out))
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
        .map_err(|e| format!("cannot decrypt the Microsoft 365 sign-in: {e}"))?;
        Ok(take(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn graph_requires_expected_reply_fields() {
        for bad in [json!({}), json!({"value": {}})] {
            assert!(parse_unread(1, &bad).is_err());
            assert!(parse_events(&bad).is_err());
        }
        assert!(unread_count(&json!({})).is_err());
        assert!(unread_count(&json!({"unreadItemCount": "0"})).is_err());
        assert_eq!(unread_count(&json!({"unreadItemCount": 0})).unwrap(), 0);
    }

    #[test]
    fn graph_time_zones_handle_aliases_and_autumn_overlap() {
        let page = |zone: &str| {
            json!({"value": [{
                "start": {"dateTime": "2026-10-25T02:15:00", "timeZone": zone},
                "end": {"dateTime": "2026-10-25T02:45:00", "timeZone": zone}
            }]})
        };
        for alias in ["utc", "Etc/UTC", "tzone://Microsoft/Utc"] {
            let (events, _) = parse_events(&page(alias)).unwrap();
            assert_eq!(
                events[0].start.with_timezone(&Utc).to_rfc3339(),
                "2026-10-25T02:15:00+00:00"
            );
        }
        let (events, _) = parse_events(&page("Europe/Oslo")).unwrap();
        assert_eq!(
            events[0].start.with_timezone(&Utc).to_rfc3339(),
            "2026-10-25T00:15:00+00:00"
        );
        assert!(parse_events(&page("Unknown Zone"))
            .err()
            .unwrap()
            .contains("Unknown Zone"));
    }

    #[test]
    fn debug_hides_sign_in_secrets() {
        let stored = Stored::new(&M365Cfg::default(), "secret-refresh".into());
        assert!(!format!("{stored:?}").contains("secret-refresh"));
        assert!(!format!("{:?}", Redirect::Code("secret-code".into())).contains("secret-code"));
    }

    #[test]
    fn client_ids_and_tenants() {
        assert!(valid_client_id("0b1e6f2a-4c3d-4e5f-8a9b-0c1d2e3f4a5b"));
        assert!(valid_client_id(" 0B1E6F2A-4C3D-4E5F-8A9B-0C1D2E3F4A5B "));
        for bad in [
            "",
            "0b1e6f2a4c3d4e5f8a9b0c1d2e3f4a5b",
            "0b1e6f2a-4c3d-4e5f-8a9b-0c1d2e3f4a5g",
        ] {
            assert!(!valid_client_id(bad), "{bad}");
        }
        for good in [
            "organizations",
            "common",
            "contoso.onmicrosoft.com",
            "example.com",
        ] {
            assert!(valid_tenant(good), "{good}");
        }
        for bad in [
            "",
            "a/b",
            "evil.example/x?",
            "..",
            ".x",
            "a b",
            "x@y",
            "a\\b",
        ] {
            assert!(!valid_tenant(bad), "{bad}");
        }
    }

    #[test]
    fn provider_names() {
        assert!(is_m365("m365"));
        assert!(is_m365(" M365 "));
        assert!(!is_m365("imap"));
        assert!(!is_m365(""));
    }

    #[test]
    fn query_values_are_encoded_and_keys_kept() {
        assert_eq!(
            graph_url("me/x", &[("$filter", "isRead eq false"), ("$top", "30")]),
            "https://graph.microsoft.com/v1.0/me/x?$filter=isRead%20eq%20false&$top=30"
        );
        assert_eq!(
            graph_url("me/y", &[("a", "1&b=2#\"")]),
            "https://graph.microsoft.com/v1.0/me/y?a=1%26b%3D2%23%22"
        );
    }

    #[test]
    fn unread_uses_subject_then_sender() {
        let messages = json!({"value": [
            {"subject": "Quarterly\r\n  report", "from": {"emailAddress": {"name": "Kari", "address": "k@x.no"}}},
            {"subject": "", "from": {"emailAddress": {"name": "Ola", "address": "o@x.no"}}},
            {"subject": null, "from": {"emailAddress": {"name": "", "address": "a@x.no"}}},
            {}
        ]});
        let unread = parse_unread(42, &messages).unwrap();
        assert_eq!(unread.count, 42);
        assert_eq!(
            unread.subjects,
            ["Quarterly report", "Ola", "a@x.no", "(no subject)"]
        );
        // The count never says less than what is listed.
        assert_eq!(parse_unread(1, &messages).unwrap().count, 4);
        assert!(parse_unread(0, &json!({})).is_err());
    }

    #[test]
    fn events_skip_all_day_and_cancelled_and_read_utc() {
        let page = json!({
            "value": [
                {"subject": "Standup", "isAllDay": false, "isCancelled": false,
                 "start": {"dateTime": "2026-11-17T08:00:00.0000000", "timeZone": "UTC"},
                 "end": {"dateTime": "2026-11-17T08:15:00.0000000", "timeZone": "UTC"}},
                {"subject": "Holiday", "isAllDay": true,
                 "start": {"dateTime": "2026-11-17T00:00:00.0000000"},
                 "end": {"dateTime": "2026-11-18T00:00:00.0000000"}},
                {"subject": "Dropped", "isCancelled": true,
                 "start": {"dateTime": "2026-11-17T09:00:00"},
                 "end": {"dateTime": "2026-11-17T10:00:00"}},
                {"subject": "  ", "start": {"dateTime": "2026-11-17T11:00:00"},
                 "end": {"dateTime": "2026-11-17T12:00:00"}},
                {"subject": "No times"}
            ],
            "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/calendarView?$skip=100"
        });
        let (events, next) = parse_events(&page).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].summary, "Standup");
        assert_eq!(
            events[0].start.with_timezone(&Utc).to_rfc3339(),
            "2026-11-17T08:00:00+00:00"
        );
        assert_eq!(events[1].summary, "(busy)");
        assert!(next.unwrap().starts_with(GRAPH));
    }

    #[test]
    fn events_honour_a_named_time_zone() {
        // 09:00 in Oslo in January is 08:00 UTC, not 09:00.
        let page = json!({"value": [{
            "subject": "Oslo", "isAllDay": false, "isCancelled": false,
            "start": {"dateTime": "2026-01-15T09:00:00", "timeZone": "Europe/Oslo"},
            "end": {"dateTime": "2026-01-15T10:00:00", "timeZone": "Europe/Oslo"}
        }]});
        let (events, _) = parse_events(&page).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].start.with_timezone(&Utc).to_rfc3339(),
            "2026-01-15T08:00:00+00:00"
        );
    }

    #[test]
    fn account_name_comes_from_the_id_token() {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let token = |claims: Value| {
            format!(
                "e30.{}.sig",
                engine.encode(serde_json::to_vec(&claims).unwrap())
            )
        };
        assert_eq!(
            account_from_id_token(&token(
                json!({"name": "Kari", "preferred_username": "kari@example.com"})
            )),
            Some("kari@example.com".into())
        );
        assert_eq!(
            account_from_id_token(&token(json!({"name": "Kari"}))),
            Some("Kari".into())
        );
        assert_eq!(account_from_id_token("not-a-jwt"), None);
    }

    #[test]
    fn oauth_errors_carry_a_hint() {
        let e = oauth_error(
            "sign-in",
            400,
            Some("invalid_client"),
            Some("AADSTS7000218: The request body must contain client_assertion.\r\nTrace ID: 1"),
        );
        assert!(e.contains("AADSTS7000218"), "{e}");
        assert!(e.contains("Allow public client flows"), "{e}");
        assert!(!e.contains("Trace ID"), "{e}");
        assert_eq!(oauth_error("x", 400, Some("bad"), None), "x: HTTP 400, bad");
    }

    #[test]
    fn graph_errors_read_the_message() {
        let body = r#"{"error":{"code":"ErrorAccessDenied","message":"Access is denied."}}"#;
        assert_eq!(
            graph_error("inbox", 403, body),
            "inbox: HTTP 403, Access is denied. (the app needs Mail.Read and Calendars.Read, with consent)"
        );
        assert_eq!(graph_error("inbox", 500, "oops"), "inbox: HTTP 500");
    }

    #[test]
    fn stored_tokens_belong_to_one_app_tenant_and_account() {
        let cfg = M365Cfg {
            client_id: "0B1E6F2A-4C3D-4E5F-8A9B-0C1D2E3F4A5B".into(),
            tenant: "Organizations".into(),
            account: "a@example.com".into(),
        };
        let stored = Stored::new(&cfg, "r".into());
        assert!(stored.matches(&cfg));
        for other in [
            M365Cfg {
                tenant: "example.com".into(),
                ..cfg.clone()
            },
            M365Cfg {
                account: "b@example.com".into(),
                ..cfg.clone()
            },
            M365Cfg {
                account: String::new(),
                ..cfg.clone()
            },
        ] {
            assert!(!stored.matches(&other), "{other:?}");
        }
        // A cached access token follows the same key.
        let first = Account {
            id: 200,
            cfg: cfg.clone(),
        };
        let second = Account {
            id: 201,
            cfg: M365Cfg {
                account: "b@example.com".into(),
                ..cfg.clone()
            },
        };
        for (account, token) in [(&first, "a"), (&second, "b")] {
            ACCESS.lock().unwrap().insert(
                account.id,
                cached_access(&account.cfg, token.into(), Some(3600)),
            );
        }
        assert_eq!(cached_token(&first).as_deref(), Some("a"));
        assert_eq!(cached_token(&second).as_deref(), Some("b"));
        let switched = Account {
            id: first.id,
            cfg: second.cfg.clone(),
        };
        assert_eq!(cached_token(&switched), None);
        forget(&switched);
        assert!(cached_token(&first).is_some(), "not this account's token");
        forget(&first);
        assert_eq!(cached_token(&first), None);
        assert!(cached_token(&second).is_some());
        forget(&second);

        assert!(same_sign_in(
            &cfg,
            &M365Cfg {
                tenant: " organizations ".into(),
                ..cfg.clone()
            }
        ));
        assert!(!same_sign_in(&cfg, &second.cfg));
        let named = |name: &str| M365Cfg {
            account: name.into(),
            ..cfg.clone()
        };
        assert!(same_sign_in(
            &named("Kari@Example.com"),
            &named("kari@example.com")
        ));
        for name in ["Kari", "Microsoft 365"] {
            assert!(!same_sign_in(&named(name), &named(name)), "{name}");
        }
        assert!(!same_sign_in(&M365Cfg::default(), &M365Cfg::default()));
    }

    #[test]
    fn pkce_is_base64url_sha256() {
        // Checked against Python: base64.urlsafe_b64encode(hashlib.sha256(v).digest())
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mJ92VMwmwbmdiGDs5nOOXnV67f2").unwrap(),
            "V0lsytz16o-yaePKwdfRpxnJTd73PHopF2hMPl2Vops"
        );
        let a = random_token(32).unwrap();
        assert_eq!(a.len(), 43);
        assert_ne!(a, random_token(32).unwrap());
    }

    #[test]
    fn redirects_need_our_state() {
        assert_eq!(
            read_redirect("GET /?code=abc%2Bd&state=s1 HTTP/1.1", "s1"),
            Redirect::Code("abc+d".into())
        );
        // Without our state: ignored, so it can neither sign in nor end the
        // real sign-in.
        assert_eq!(
            read_redirect("GET /?code=abc&state=other HTTP/1.1", "s1"),
            Redirect::Other
        );
        assert_eq!(
            read_redirect("GET /?code=abc HTTP/1.1", "s1"),
            Redirect::Other
        );
        assert_eq!(
            read_redirect("GET /?error=access_denied&state=x HTTP/1.1", "s1"),
            Redirect::Other
        );
        match read_redirect(
            "GET /?error=access_denied&error_description=AADSTS53003%3A+Blocked&state=s1 HTTP/1.1",
            "s1",
        ) {
            Redirect::Failed(e) => assert!(e.contains("Conditional Access"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            read_redirect("GET /favicon.ico HTTP/1.1", "s1"),
            Redirect::Other
        );
        assert_eq!(
            read_redirect("POST /?code=a&state=s1 HTTP/1.1", "s1"),
            Redirect::Other
        );
        assert_eq!(read_redirect("", "s1"), Redirect::Other);
    }

    #[test]
    fn browser_sign_in_url_and_loopback() {
        let cfg = M365Cfg {
            client_id: "0b1e6f2a-4c3d-4e5f-8a9b-0c1d2e3f4a5b".into(),
            tenant: "organizations".into(),
            account: String::new(),
        };
        let s = start_browser_sign_in(&cfg).unwrap();
        assert!(s.url.starts_with(
            "https://login.microsoftonline.com/organizations/oauth2/v2.0/authorize?client_id=0b1e6f2a-"
        ));
        assert!(s.url.contains("code_challenge_method=S256"));
        assert!(s.url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A"));
        assert!(s.redirect_uri.starts_with("http://localhost:"));
        // The browser's request is answered and its code returned.
        let port = s.listeners[0].local_addr().unwrap().port();
        let state = s.state.clone();
        let browser = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(
                c,
                "GET /?code=xyz&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            let mut reply = String::new();
            c.read_to_string(&mut reply).unwrap();
            reply
        });
        let (stream, _) = loop {
            if let Ok(conn) = s.listeners[0].accept() {
                break conn;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            answer_redirect(stream, &s.state),
            Redirect::Code("xyz".into())
        );
        assert!(browser.join().unwrap().starts_with("HTTP/1.1 200 OK"));
    }

    #[test]
    fn dpapi_round_trip() {
        let secret = b"refresh-token-for-test";
        let sealed = dpapi::protect(secret).unwrap();
        assert!(!sealed.windows(secret.len()).any(|w| w == secret));
        assert_eq!(dpapi::unprotect(&sealed).unwrap(), secret);
        assert!(dpapi::unprotect(b"garbage").is_err());
    }

    #[test]
    fn nothing_is_fetched_with_bad_settings() {
        let cfg = M365Cfg {
            client_id: "not-a-guid".into(),
            tenant: "organizations".into(),
            account: "x".into(),
        };
        assert!(start_sign_in(&cfg).is_err());
        assert!(unread(&Account { id: 0, cfg })
            .unwrap_err()
            .contains("GUID"));
    }
}
