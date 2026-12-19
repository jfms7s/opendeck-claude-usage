use super::{
    Limit, MonthlyUsage, SurfaceShare, UsageDetails, UsageSnapshot, UsageSource, UsageSourceError,
    WindowUsage,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The endpoint Claude Code's own `/usage` reads. Undocumented, so its
/// shape could change without notice - `parse_snapshot` only depends on
/// the handful of fields it actually needs.
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Fetches usage straight from Anthropic's API on every `read`, using the
/// OAuth access token Claude Code keeps in `~/.claude/.credentials.json` on
/// Linux and in the login Keychain on macOS (see `CredentialsLocation`).
/// Unthrottled on its own - wrap it in `CachedUsageSource`.
///
/// The token is only ever read and sent in the `Authorization` header;
/// the plugin never refreshes it itself or writes the credentials.
/// Refreshing rotates the refresh token, so a second refresher racing
/// Claude Code could silently log it out. When the token has expired, a
/// `Renewer` (Linux) asks Claude Code to renew it - `claude auth status`
/// refreshes through Claude Code's own code path - and the credentials
/// are read again; otherwise the expiry surfaces as a `Credentials` error
/// until Claude Code (CLI, desktop app or IDE extension) next runs. A token
/// the API refuses with a 401 is held back (`RefusedToken`): reads answer
/// `Unauthorized` without a request until the stored token changes or
/// `REFUSED_TOKEN_HOLD` has passed, when it is sent once more.
pub struct ApiUsageSource {
    credentials: CredentialsLocation,
    renewer: Option<Renewer>,
    /// What the last renewal that ran ended with (the detail of its
    /// `expired` error), repeated while the renewer cools down so a login
    /// that stays expired gives the cache one unchanged error - and one
    /// warning - rather than two that take turns.
    last_renewal: Mutex<Option<String>>,
    transport: Box<dyn Transport>,
    refused: RefusedToken,
}

impl ApiUsageSource {
    pub fn new(credentials: CredentialsLocation) -> Self {
        Self::with_transport(credentials, Box::new(Https::new()))
    }

    fn with_transport(credentials: CredentialsLocation, transport: Box<dyn Transport>) -> Self {
        Self {
            credentials,
            renewer: None,
            last_renewal: Mutex::new(None),
            transport,
            refused: RefusedToken::new(),
        }
    }

    /// Asks `renewer` to renew an expired token before giving up on it.
    pub fn with_renewer(mut self, renewer: Renewer) -> Self {
        self.renewer = Some(renewer);
        self
    }

    /// The access token to send: read from the credentials, and - if it
    /// has expired - renewed by Claude Code and read again.
    async fn token(&self) -> Result<String, UsageSourceError> {
        let token = read_token(&self.credentials.read().await?, Utc::now())?;
        if !token.expired {
            return Ok(token.access);
        }
        // Without a refresh token there is nothing Claude Code could renew
        // with (e.g. it has just signed out): don't run it.
        let Some(renewer) = self.renewer.as_ref().filter(|_| token.renewable) else {
            return Err(expired(EXPIRED_OPEN_CLAUDE));
        };
        let outcome = match renewer.renew().await {
            Renewal::CoolingDown => {
                let last = self.last_renewal().clone();
                return Err(expired(last.as_deref().unwrap_or(EXPIRED_RETRYING)));
            }
            Renewal::Unavailable => return Err(expired(EXPIRED_OPEN_CLAUDE)),
            Renewal::Failed(why) => format!("{why}; {EXPIRED_OPEN_CLAUDE}"),
            Renewal::Ran => {
                // Whatever `claude` did, only a fresh token in the
                // credentials counts.
                let token = read_token(&self.credentials.read().await?, Utc::now())?;
                if !token.expired {
                    log::info!("Claude Code renewed the expired OAuth access token");
                    *self.last_renewal() = None;
                    return Ok(token.access);
                }
                format!("`claude auth status` did not renew it; {EXPIRED_OPEN_CLAUDE}")
            }
        };
        *self.last_renewal() = Some(outcome.clone());
        Err(expired(&outcome))
    }

    fn last_renewal(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        // Plain data, valid after any panic.
        self.last_renewal.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `~/.claude/.credentials.json` - where Claude Code stores its OAuth
    /// login on Linux (and on macOS when it can't use the Keychain).
    pub fn default_credentials_path() -> PathBuf {
        crate::paths::home().join(".claude/.credentials.json")
    }
}

impl Default for ApiUsageSource {
    /// The platform's credentials store; on Linux, an expired token is
    /// renewed through Claude Code. macOS keeps the plain expiry error:
    /// it is frozen until the Mac checklist has been run once (see
    /// `CLAUDE.md`'s Scope).
    fn default() -> Self {
        let source = Self::new(CredentialsLocation::platform_default());
        if cfg!(target_os = "macos") {
            source
        } else {
            source.with_renewer(Renewer::default())
        }
    }
}

const EXPIRED_OPEN_CLAUDE: &str = "open Claude Code to renew it";
/// While the renewer cools down with no outcome of its own to repeat (its
/// last run renewed the token, which has expired again since).
const EXPIRED_RETRYING: &str =
    "Claude Code could not renew it less than 10 minutes ago; open Claude Code to renew it now";

fn expired(detail: &str) -> UsageSourceError {
    UsageSourceError::Credentials(format!("access token expired; {detail}"))
}

/// Claude Code empties both tokens when its login ends (signed out, or the
/// login hit its time limit). Only a new login fixes that, so say so rather
/// than "open Claude Code".
fn signed_out() -> UsageSourceError {
    UsageSourceError::Credentials(
        "Claude Code is signed out; run `claude` and log in with /login".to_string(),
    )
}

/// Gets an expired OAuth token renewed by Claude Code itself: runs
/// `claude auth status --json`, which refreshes an expired access token
/// through Claude Code's own refresh path and writes the new tokens back
/// to its store, and sends no token request while the token is fresh.
/// The plugin never uses the refresh token (it only checks one is there),
/// so it can't race Claude Code over a rotated one. Its output (account
/// email, org) is discarded.
pub struct Renewer {
    /// Where to look for `claude` when `PATH` has none (OpenDeck started
    /// from a desktop session often lacks `~/.local/bin`).
    home: Option<PathBuf>,
    /// `PATH` to search, as for `std::env::split_paths`.
    path: Option<std::ffi::OsString>,
    /// A run (its whole process group) is killed after this. The usage
    /// cache waits for it, so no longer than the Keychain read's 10 s.
    timeout: Duration,
    /// At most one run per this long, whatever its outcome. (Finding no
    /// `claude` is not a run.)
    cooldown: Duration,
    last_run: Mutex<Option<Instant>>,
}

/// What a `Renewer::renew` call did.
#[derive(Debug, PartialEq)]
enum Renewal {
    /// `claude auth status` exited 0; read the credentials again.
    Ran,
    /// No `claude` executable was found.
    Unavailable,
    /// A run started within the cooldown; nothing was run.
    CoolingDown,
    /// It could not run, timed out or exited non-zero.
    Failed(String),
}

impl Default for Renewer {
    fn default() -> Self {
        Self::new(
            std::env::var_os("HOME").map(PathBuf::from),
            std::env::var_os("PATH"),
        )
    }
}

impl Renewer {
    pub fn new(home: Option<PathBuf>, path: Option<std::ffi::OsString>) -> Self {
        Self {
            home,
            path,
            timeout: Duration::from_secs(10),
            cooldown: Duration::from_secs(10 * 60),
            last_run: Mutex::new(None),
        }
    }

    /// The `claude` to run: the first executable `claude` in an absolute
    /// `PATH` entry, else the native installer's `~/.local/bin/claude`,
    /// else the older `~/.claude/local/claude`.
    fn claude(&self) -> Option<PathBuf> {
        let on_path = self
            .path
            .iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("claude"));
        let in_home = self
            .home
            .iter()
            .filter(|home| home.is_absolute())
            .flat_map(|home| {
                [
                    home.join(".local/bin/claude"),
                    home.join(".claude/local/claude"),
                ]
            });
        on_path.chain(in_home).find(|p| is_executable(p))
    }

    async fn renew(&self) -> Renewal {
        let Some(claude) = self.claude() else {
            return Renewal::Unavailable;
        };
        {
            let mut last = self.last_run.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|at| at.elapsed() < self.cooldown) {
                return Renewal::CoolingDown;
            }
            *last = Some(Instant::now());
        }
        log::info!("OAuth access token expired; asking Claude Code to renew it");
        let mut command = tokio::process::Command::new(&claude);
        command
            .args(["auth", "status", "--json"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Its own process group, so a timeout kills anything it started.
            .process_group(0)
            // The credentials read here are `~/.claude`'s, so renew those.
            .env_remove("CLAUDE_CONFIG_DIR")
            .kill_on_drop(true);
        // Not the plugin's folder: run where a user's own `claude` would.
        if let Some(home) = self.home.as_deref().filter(|h| h.is_dir()) {
            command.current_dir(home);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => return Renewal::Failed(format!("could not run claude: {}", e.kind())),
        };
        let pid = child.id();
        match tokio::time::timeout(self.timeout, child.wait()).await {
            Err(_) => {
                if let Some(pgid) = pid.and_then(|p| libc::pid_t::try_from(p).ok()) {
                    // SAFETY: plain syscall; the child has not been reaped
                    // (`wait` did not finish), so its id still names its group.
                    unsafe { libc::kill(-pgid, libc::SIGKILL) };
                }
                Renewal::Failed("`claude auth status` timed out".to_string())
            }
            Ok(Err(e)) => Renewal::Failed(format!("`claude auth status` failed: {}", e.kind())),
            Ok(Ok(status)) if status.success() => Renewal::Ran,
            Ok(Ok(status)) => Renewal::Failed(match status.code() {
                Some(code) => format!("`claude auth status` exited {code}"),
                None => "`claude auth status` was killed".to_string(),
            }),
        }
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Where Claude Code's OAuth login (the credentials JSON) is read from.
pub enum CredentialsLocation {
    /// A credentials file - Claude Code's store on Linux.
    File(PathBuf),
    /// The macOS login Keychain, read the way Claude Code itself reads it.
    Keychain(Keychain),
}

/// Claude Code writes its login with `/usr/bin/security add-generic-password`,
/// so the item's access list trusts that tool: reading it through the same
/// tool needs no Keychain prompt, even after this plugin is updated.
pub struct Keychain {
    pub service: String,
    pub account: String,
    /// `/usr/bin/security`; a field so tests can stand in a script.
    pub security: PathBuf,
    /// Read when the Keychain has no item (`security` exit 44): Claude Code
    /// falls back to the credentials file when it can't use the Keychain.
    pub fallback: PathBuf,
    /// 10 s, like Claude Code (see `keychain_default`).
    pub timeout: Duration,
}

/// `security`'s exit status for "The specified item could not be found".
const SECURITY_ITEM_NOT_FOUND: i32 = 44;
const NO_LOGIN: &str = "no Claude Code login in the Keychain or ~/.claude/.credentials.json";

/// The Keychain account Claude Code uses: `$USER`, or the login name when
/// that is empty or unset (`process.env.USER || os.userInfo().username`),
/// then a fixed name unless it is all `[A-Za-z0-9._-]`.
fn keychain_account(user: Option<&str>, login: Option<&str>) -> String {
    let name = user.filter(|u| !u.is_empty()).or(login).unwrap_or("");
    if !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        name.to_string()
    } else {
        "claude-code-user".to_string()
    }
}

/// This process's login name from the user database (what Node's
/// `os.userInfo().username` returns).
fn login_name() -> Option<String> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: `pwd` is plain data getpwuid_r fills in; `buf` is valid for
    // `buf.len()` bytes and outlives every pointer read from `pwd`.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(pwd.pw_name)
            .to_str()
            .ok()
            .map(str::to_string)
    }
}

/// How Claude Code reads its login on macOS.
fn keychain_default(user: Option<&str>, fallback: Option<PathBuf>) -> Keychain {
    let login = login_name();
    Keychain {
        service: "Claude Code-credentials".to_string(),
        account: keychain_account(user, login.as_deref()),
        security: PathBuf::from("/usr/bin/security"),
        fallback: fallback.unwrap_or_else(ApiUsageSource::default_credentials_path),
        timeout: Duration::from_secs(10),
    }
}

impl CredentialsLocation {
    /// The Keychain on macOS, the credentials file elsewhere.
    pub fn platform_default() -> Self {
        let file = ApiUsageSource::default_credentials_path();
        if cfg!(target_os = "macos") {
            let user = std::env::var("USER").ok();
            Self::Keychain(keychain_default(user.as_deref(), Some(file)))
        } else {
            Self::File(file)
        }
    }

    /// The credentials JSON. Errors never carry what `security` printed:
    /// on success its output is the token itself.
    pub async fn read(&self) -> Result<String, UsageSourceError> {
        match self {
            Self::File(path) => {
                read_credentials_file(path, |e| UsageSourceError::Credentials(e.to_string())).await
            }
            Self::Keychain(k) => k.read().await,
        }
    }
}

/// Reads a credentials file. A missing file is no login (`missing` makes
/// that error), and so is one that isn't text, like one that doesn't parse:
/// the store answered, but not with a usable login. A file that is there but
/// can't be read (permissions, I/O, a directory) is a store failure.
async fn read_credentials_file(
    path: &Path,
    missing: impl FnOnce(&std::io::Error) -> UsageSourceError,
) -> Result<String, UsageSourceError> {
    tokio::fs::read_to_string(path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => missing(&e),
            std::io::ErrorKind::InvalidData => {
                UsageSourceError::Credentials("credentials file is not text".to_string())
            }
            _ => UsageSourceError::CredentialsStore(e.to_string()),
        })
}

impl Keychain {
    /// No item (and no fallback file), or an item that isn't text, is no
    /// login. `security` failing, timing out or being killed - a locked or
    /// denied Keychain among them - is a store failure: retrying that soon
    /// could repeat an unlock prompt.
    async fn read(&self) -> Result<String, UsageSourceError> {
        let child = tokio::process::Command::new(&self.security)
            .args([
                "find-generic-password",
                "-a",
                &self.account,
                "-s",
                &self.service,
                "-w",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                UsageSourceError::CredentialsStore(format!("could not run security: {}", e.kind()))
            })?;
        let output = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| UsageSourceError::CredentialsStore("Keychain read timed out".to_string()))?
            .map_err(|e| {
                UsageSourceError::CredentialsStore(format!("Keychain read failed: {}", e.kind()))
            })?;
        match output.status.code() {
            Some(0) => String::from_utf8(output.stdout)
                .map(|s| s.trim().to_string())
                .map_err(|_| {
                    UsageSourceError::Credentials("Keychain item is not text".to_string())
                }),
            Some(SECURITY_ITEM_NOT_FOUND) => {
                read_credentials_file(&self.fallback, |_| {
                    UsageSourceError::Credentials(NO_LOGIN.to_string())
                })
                .await
            }
            Some(code) => Err(UsageSourceError::CredentialsStore(format!(
                "Keychain read failed (security exited {code})"
            ))),
            None => Err(UsageSourceError::CredentialsStore(
                "Keychain read failed (security was killed)".to_string(),
            )),
        }
    }
}

#[derive(Deserialize)]
struct RawCredentials {
    #[serde(rename = "claudeAiOauth")]
    oauth: RawOauth,
}

#[derive(Deserialize)]
struct RawOauth {
    #[serde(rename = "accessToken")]
    access_token: String,
    /// Unix epoch milliseconds.
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
    /// Only whether there is one: the value is never kept or used.
    #[serde(rename = "refreshToken", default, deserialize_with = "is_present")]
    has_refresh_token: bool,
}

/// True for a non-empty string; any other value (or type) is false, never
/// a parse error.
fn is_present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(matches!(value, serde_json::Value::String(s) if !s.is_empty()))
}

/// The access token from the credentials JSON, and whether it has expired
/// (an expired one is never sent: the request could only come back 401).
struct Token {
    access: String,
    expired: bool,
    /// Whether a refresh token is there for Claude Code to renew with.
    renewable: bool,
}

/// Pulls the access token out of the credentials file's contents, refusing
/// one that has already expired (or is empty: signed out) rather than
/// sending a request that can only come back 401.
#[cfg(test)]
fn parse_token(json: &str, now: DateTime<Utc>) -> Result<String, UsageSourceError> {
    let token = read_token(json, now)?;
    if token.expired {
        return Err(expired(EXPIRED_OPEN_CLAUDE));
    }
    Ok(token.access)
}

fn read_token(json: &str, now: DateTime<Utc>) -> Result<Token, UsageSourceError> {
    // serde_json's message quotes the offending value - which here could be
    // the token itself (e.g. if `claudeAiOauth` were ever stored as a
    // string). Errors are logged, so only say where and what kind.
    let raw: RawCredentials = serde_json::from_str(json).map_err(|e| {
        UsageSourceError::Credentials(format!(
            "unreadable credentials file ({:?} error at line {}, column {})",
            e.classify(),
            e.line(),
            e.column()
        ))
    })?;
    // An empty token can't be sent, whatever its expiry says.
    if raw.oauth.access_token.trim().is_empty() {
        return Err(signed_out());
    }
    let expired = raw
        .oauth
        .expires_at
        .is_some_and(|ms| ms <= now.timestamp_millis());
    Ok(Token {
        access: raw.oauth.access_token,
        expired,
        renewable: raw.oauth.has_refresh_token,
    })
}

#[derive(Deserialize)]
struct RawUsage {
    /// `null` (or missing) when no window is running - seen for
    /// `five_hour` from 2026-11-14 on. It reads as an idle window rather
    /// than failing the whole snapshot.
    #[serde(default)]
    five_hour: Option<RawWindow>,
    #[serde(default)]
    seven_day: Option<RawWindow>,
    /// Missing on some accounts (or in a future response shape): that
    /// only means extra usage isn't enabled, not that nothing parsed.
    #[serde(default)]
    extra_usage: Option<RawExtraUsage>,
    /// Taken as raw JSON and read leniently (`parse_details`): a change
    /// in their shape must never fail the windows above.
    #[serde(default)]
    seven_day_breakdown: serde_json::Value,
    #[serde(default)]
    limits: serde_json::Value,
}

#[derive(Deserialize)]
struct RawWindow {
    utilization: f64,
    resets_at: Option<String>,
    #[serde(default)]
    locked_reason: serde_json::Value,
}

/// A non-empty string, or nothing (whatever else the value is).
fn text(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn timestamp(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    value
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

/// `seven_day_breakdown.rows` and `limits[]`. A row or entry missing
/// what identifies it (or its share) is skipped, not an error.
fn parse_details(raw: &RawUsage) -> UsageDetails {
    let rows = raw.seven_day_breakdown["rows"].as_array();
    let weekly_shares = rows
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let key = text(&row["key"])?;
            Some(SurfaceShare {
                name: text(&row["display_name"]).unwrap_or_else(|| key.clone()),
                percent: row["percent"].as_f64()?,
                key,
            })
        })
        .collect();
    let limits = raw
        .limits
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(Limit {
                kind: text(&entry["kind"])?,
                group: text(&entry["group"]),
                percent: entry["percent"].as_f64(),
                severity: text(&entry["severity"]),
                resets_at: timestamp(&entry["resets_at"]),
                is_active: entry["is_active"].as_bool().unwrap_or(false),
            })
        })
        .collect();
    UsageDetails {
        weekly_shares,
        limits,
        session_locked: raw.five_hour.as_ref().and_then(|w| text(&w.locked_reason)),
        weekly_locked: raw.seven_day.as_ref().and_then(|w| text(&w.locked_reason)),
    }
}

#[derive(Deserialize)]
struct RawExtraUsage {
    is_enabled: bool,
    #[serde(default)]
    used_credits: Option<f64>,
    #[serde(default)]
    monthly_limit: Option<f64>,
    #[serde(default)]
    utilization: Option<f64>,
}

/// A window, or an idle one (0%, no reset time) when the response has none.
fn parse_window(raw: Option<&RawWindow>) -> WindowUsage {
    let Some(raw) = raw else {
        return WindowUsage {
            percent: 0.0,
            resets_at: None,
        };
    };
    WindowUsage {
        percent: raw.utilization,
        // A malformed timestamp is treated as "no reset info" rather than a
        // hard parse failure - the rest of the snapshot is still usable.
        resets_at: raw
            .resets_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc)),
    }
}

fn parse_snapshot(json: &str) -> Result<UsageSnapshot, UsageSourceError> {
    let raw: RawUsage =
        serde_json::from_str(json).map_err(|e| UsageSourceError::Parse(e.to_string()))?;
    // One missing window is an idle one; neither is not a usage answer at
    // all (an error body, a new shape) and must not overwrite good numbers.
    if raw.five_hour.is_none() && raw.seven_day.is_none() {
        return Err(UsageSourceError::Parse(
            "usage response has neither a five_hour nor a seven_day window".to_string(),
        ));
    }
    let details = parse_details(&raw);
    Ok(UsageSnapshot {
        session: parse_window(raw.five_hour.as_ref()),
        weekly: parse_window(raw.seven_day.as_ref()),
        // `used_credits`/`monthly_limit` are taken as-is and treated as
        // decimal dollar amounts (e.g. 12.5 == $12.50), not minor units
        // that would need scaling by some `decimal_places` field. This is
        // unverified: the account used to build this plugin has never had
        // `extra_usage` enabled, so there's no real sample to check the
        // assumption against. If a real account later shows fractional-cent
        // drift here, that's the first place to look.
        monthly: match raw.extra_usage {
            Some(extra) => MonthlyUsage {
                enabled: extra.is_enabled,
                percent: extra.utilization,
                used_dollars: extra.used_credits,
                limit_dollars: extra.monthly_limit,
            },
            None => MonthlyUsage {
                enabled: false,
                percent: None,
                used_dollars: None,
                limit_dollars: None,
            },
        },
        details,
    })
}

/// The error for a non-2xx response: only the status (never the body),
/// plus `Retry-After` (in seconds) on a 429. A 401 is the token being
/// refused; a 403 is a failed request like any other, since proxies,
/// region and edge blocks answer 403 whatever the token.
fn status_error(status: reqwest::StatusCode, retry_after: Option<&str>) -> UsageSourceError {
    match status {
        reqwest::StatusCode::TOO_MANY_REQUESTS => UsageSourceError::RateLimited {
            retry_after_secs: retry_after.and_then(|v| v.trim().parse().ok()),
        },
        reqwest::StatusCode::UNAUTHORIZED => {
            UsageSourceError::Unauthorized(format!("HTTP {status}"))
        }
        _ => UsageSourceError::Request(format!("HTTP {status}")),
    }
}

/// How long a token refused with a 401 is held back before it is sent once
/// more. Equal to the cache's longest backoff (`main.rs`'s `USAGE_POLICY`),
/// so a dead token costs no more requests than a backed-off failure would.
pub(crate) const REFUSED_TOKEN_HOLD: Duration = Duration::from_secs(10 * 60);

/// The token the API last refused (401), held back for `REFUSED_TOKEN_HOLD`:
/// the cache retries a refusal every 30 s, and resending a token that can
/// only be refused would spend the account's shared rate limit. A one-off
/// 401 must not block a good token for long, so after the hold it is sent
/// once more (another 401 starts a new hold). The last
/// `REMEMBERED_REFUSALS` refused tokens are each held, so dead tokens
/// taking turns in the store are not each sent on every retry. Kept in
/// memory as hashes under a per-process random key - never the token
/// itself - with each refusal's status and time. Deliberately not `Debug`.
struct RefusedToken {
    key: RandomState,
    refused: Mutex<Vec<Refusal>>,
}

/// How many refused tokens `RefusedToken` holds back at once.
const REMEMBERED_REFUSALS: usize = 4;

struct Refusal {
    hash: u64,
    status: String,
    at: tokio::time::Instant,
}

impl RefusedToken {
    fn new() -> Self {
        Self {
            key: RandomState::new(),
            refused: Mutex::new(Vec::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Refusal>> {
        // Plain data, valid after any panic.
        self.refused.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The error to answer instead of sending `token`, while it is held.
    fn check(&self, token: &str) -> Result<(), UsageSourceError> {
        let hash = self.key.hash_one(token);
        match self
            .lock()
            .iter()
            .find(|r| r.hash == hash && r.at.elapsed() < REFUSED_TOKEN_HOLD)
        {
            Some(r) => Err(UsageSourceError::Unauthorized(format!(
                "{}; not sent again for {} minutes unless Claude Code stores a new login",
                r.status,
                REFUSED_TOKEN_HOLD.as_secs() / 60
            ))),
            None => Ok(()),
        }
    }

    /// Remembers what `token` got: a refusal holds it back (from now,
    /// forgetting the oldest refusal past `REMEMBERED_REFUSALS`), an
    /// accepted token clears every record - the login works again; any
    /// other failure says nothing about it.
    fn record<T>(&self, token: &str, result: &Result<T, UsageSourceError>) {
        match result {
            Err(UsageSourceError::Unauthorized(status)) => {
                let hash = self.key.hash_one(token);
                let mut refused = self.lock();
                refused.retain(|r| r.hash != hash && r.at.elapsed() < REFUSED_TOKEN_HOLD);
                if refused.len() >= REMEMBERED_REFUSALS {
                    refused.remove(0);
                }
                refused.push(Refusal {
                    hash,
                    status: status.clone(),
                    at: tokio::time::Instant::now(),
                });
            }
            Ok(_) => self.lock().clear(),
            Err(_) => {}
        }
    }
}

/// Sends the usage request: the one seam between `ApiUsageSource` and the
/// network, so tests can see what would be sent without sending it.
#[async_trait]
trait Transport: Send + Sync {
    /// The body of a 2xx answer, or the error for anything else.
    async fn get_usage(&self, token: &str) -> Result<String, UsageSourceError>;
}

/// The real request to `USAGE_URL`.
struct Https {
    client: reqwest::Client,
}

impl Https {
    fn new() -> Self {
        // The request carries the user's OAuth token, so it goes nowhere but
        // the fixed https URL: no redirects (a 3xx is just a failed
        // request), and never plain http.
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("opendeck-claude-usage/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .build()
            .expect("reqwest client with static config");
        Self { client }
    }
}

#[async_trait]
impl Transport for Https {
    async fn get_usage(&self, token: &str) -> Result<String, UsageSourceError> {
        let response = self
            .client
            .get(USAGE_URL)
            .bearer_auth(token)
            .header("anthropic-beta", OAUTH_BETA)
            .send()
            .await
            .map_err(|e| UsageSourceError::Request(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok());
            return Err(status_error(status, retry_after));
        }
        response
            .text()
            .await
            .map_err(|e| UsageSourceError::Request(e.to_string()))
    }
}

#[async_trait]
impl UsageSource for ApiUsageSource {
    async fn read(&self) -> Result<UsageSnapshot, UsageSourceError> {
        let token = self.token().await?;
        self.refused.check(&token)?;
        let body = self.transport.get_usage(&token).await;
        self.refused.record(&token, &body);
        // A refusal just recorded answers as every held read will, so the
        // cache sees one error (and warns once) for the whole hold.
        self.refused.check(&token)?;
        parse_snapshot(&body?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    // Synthetic: the session/weekly shape is copied from a real response,
    // but the account used to build this has never had extra usage
    // enabled, so the `extra_usage` values are made up (see
    // `parse_snapshot`).
    const ENABLED_MONTHLY: &str = r#"{
        "five_hour": {"utilization": 33.0, "resets_at": "2026-09-13T22:40:00.186282+00:00"},
        "seven_day": {"utilization": 29.0, "resets_at": "2026-09-17T06:00:00.186306+00:00"},
        "extra_usage": {"is_enabled": true, "monthly_limit": 50.0, "used_credits": 12.5, "utilization": 25.0, "currency": "USD"}
    }"#;

    // A trimmed real response, keeping only the fields this plugin reads.
    const DISABLED_MONTHLY: &str = r#"{
        "five_hour": {"utilization": 33.0, "resets_at": "2026-09-13T22:40:00.186282+00:00"},
        "seven_day": {"utilization": 29.0, "resets_at": "2026-09-17T06:00:00.186306+00:00"},
        "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null, "utilization": null, "currency": null}
    }"#;

    fn noon() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 23, 12, 0, 0).unwrap()
    }

    fn credentials_expiring_at(at: DateTime<Utc>) -> String {
        format!(
            r#"{{"claudeAiOauth": {{"accessToken": "tok-123", "refreshToken": "r", "expiresAt": {}}}}}"#,
            at.timestamp_millis()
        )
    }

    #[test]
    fn parses_session_and_weekly_windows() {
        let snapshot = parse_snapshot(ENABLED_MONTHLY).unwrap();
        assert_eq!(snapshot.session.percent, 33.0);
        assert!(snapshot.session.resets_at.is_some());
        assert_eq!(snapshot.weekly.percent, 29.0);
        assert!(snapshot.weekly.resets_at.is_some());
    }

    #[test]
    fn parses_enabled_monthly_extra_usage() {
        let snapshot = parse_snapshot(ENABLED_MONTHLY).unwrap();
        assert!(snapshot.monthly.enabled);
        assert_eq!(snapshot.monthly.percent, Some(25.0));
        assert_eq!(snapshot.monthly.used_dollars, Some(12.5));
        assert_eq!(snapshot.monthly.limit_dollars, Some(50.0));
    }

    #[test]
    fn parses_disabled_monthly_extra_usage_as_none() {
        let snapshot = parse_snapshot(DISABLED_MONTHLY).unwrap();
        assert!(!snapshot.monthly.enabled);
        assert_eq!(snapshot.monthly.percent, None);
    }

    // Synthetic, in the shape of a 2026-09-23 capture of the real response
    // (key names and types copied, values made up), including the fields
    // the plugin ignores: codename windows, `spend`, more `extra_usage`.
    const WITH_DETAILS: &str = r#"{
        "five_hour": {"utilization": 100.0, "resets_at": "2026-09-13T22:40:00+00:00",
            "limit_dollars": null, "used_dollars": null, "remaining_dollars": null,
            "locked_reason": "session_limit"},
        "seven_day": {"utilization": 61.0, "resets_at": "2026-09-17T06:00:00+00:00",
            "limit_dollars": null, "used_dollars": null, "remaining_dollars": null,
            "locked_reason": null},
        "seven_day_opus": null,
        "nimbus_quill": {"utilization": 3.0, "resets_at": null, "locked_reason": null},
        "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null,
            "utilization": null, "currency": null, "decimal_places": null,
            "user_disabled": false, "daily": null},
        "limits": [
            {"kind": "session", "group": "session", "percent": 100, "severity": "critical",
             "resets_at": "2026-09-13T22:40:00+00:00", "scope": null, "is_active": true},
            {"kind": "weekly_all", "group": "weekly", "percent": 61, "severity": "warning",
             "resets_at": "2026-09-17T06:00:00+00:00", "scope": null, "is_active": false}
        ],
        "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2}, "percent": 0},
        "member_dashboard_available": false,
        "seven_day_breakdown": {
            "as_of": "2026-09-13T20:00:00+00:00",
            "window_started_at": "2026-09-10T06:00:00+00:00",
            "rows": [
                {"key": "claude_code", "display_name": "Claude Code", "percent": 48},
                {"key": "chat", "display_name": "Chats", "percent": 9},
                {"key": "cowork", "display_name": "Cowork", "percent": 0},
                {"key": "other", "display_name": "Other", "percent": 4}
            ]
        }
    }"#;

    #[test]
    fn a_response_without_the_details_parses_as_before() {
        let snapshot = parse_snapshot(DISABLED_MONTHLY).unwrap();
        assert_eq!(snapshot.session.percent, 33.0);
        assert_eq!(snapshot.weekly.percent, 29.0);
        assert_eq!(snapshot.details, UsageDetails::default());
    }

    #[test]
    fn parses_the_weekly_breakdown_limits_and_lock_reason() {
        let snapshot = parse_snapshot(WITH_DETAILS).unwrap();
        assert_eq!(snapshot.session.percent, 100.0);
        assert_eq!(snapshot.weekly.percent, 61.0);
        let d = &snapshot.details;
        let shares: Vec<_> = d
            .weekly_shares
            .iter()
            .map(|s| (s.key.as_str(), s.name.as_str(), s.percent))
            .collect();
        assert_eq!(
            shares,
            [
                ("claude_code", "Claude Code", 48.0),
                ("chat", "Chats", 9.0),
                ("cowork", "Cowork", 0.0),
                ("other", "Other", 4.0),
            ]
        );
        assert_eq!(
            d.limits,
            [
                Limit {
                    kind: "session".into(),
                    group: Some("session".into()),
                    percent: Some(100.0),
                    severity: Some("critical".into()),
                    resets_at: Some(Utc.with_ymd_and_hms(2026, 9, 13, 22, 40, 0).unwrap()),
                    is_active: true,
                },
                Limit {
                    kind: "weekly_all".into(),
                    group: Some("weekly".into()),
                    percent: Some(61.0),
                    severity: Some("warning".into()),
                    resets_at: Some(Utc.with_ymd_and_hms(2026, 9, 17, 6, 0, 0).unwrap()),
                    is_active: false,
                },
            ]
        );
        assert_eq!(d.session_locked.as_deref(), Some("session_limit"));
        assert_eq!(d.weekly_locked, None);
    }

    #[test]
    fn unexpected_detail_shapes_never_fail_the_windows() {
        for details in [
            // Wrong types for every new field.
            r#""seven_day_breakdown": "soon", "limits": {"kind": "session"}"#,
            r#""seven_day_breakdown": {"rows": {"key": "x"}}, "limits": 7"#,
            r#""seven_day_breakdown": null, "limits": null"#,
            // Rows and entries missing what identifies them, or mistyped.
            r#""seven_day_breakdown": {"rows": [{"display_name": "Chats", "percent": 9},
                {"key": "chat", "percent": "9"}, 3, null]},
               "limits": [{"percent": 5}, {"kind": 1}, "weekly", null]"#,
        ] {
            let json = format!(
                r#"{{
                    "five_hour": {{"utilization": 33.0, "resets_at": null, "locked_reason": 5}},
                    "seven_day": {{"utilization": 29.0, "resets_at": null, "locked_reason": ["x"]}},
                    {details}
                }}"#
            );
            let snapshot = parse_snapshot(&json).unwrap_or_else(|e| panic!("{details}: {e}"));
            assert_eq!(snapshot.session.percent, 33.0, "{details}");
            assert_eq!(snapshot.weekly.percent, 29.0, "{details}");
            assert_eq!(snapshot.details, UsageDetails::default(), "{details}");
        }
    }

    #[test]
    fn partial_details_keep_what_parses() {
        let json = r#"{
            "five_hour": {"utilization": 1.0, "resets_at": null, "locked_reason": "  "},
            "seven_day": {"utilization": 2.0, "resets_at": null, "locked_reason": "weekly_limit"},
            "seven_day_breakdown": {"rows": [{"key": "chat", "percent": 9.5}, {"key": "x"}]},
            "limits": [{"kind": "weekly_all", "resets_at": "not a date"}]
        }"#;
        let d = parse_snapshot(json).unwrap().details;
        // No display name: the key stands in for it.
        assert_eq!(
            d.weekly_shares,
            [SurfaceShare {
                key: "chat".into(),
                name: "chat".into(),
                percent: 9.5
            }]
        );
        assert_eq!(
            d.limits,
            [Limit {
                kind: "weekly_all".into(),
                group: None,
                percent: None,
                severity: None,
                resets_at: None,
                is_active: false,
            }]
        );
        assert_eq!(d.session_locked, None);
        assert_eq!(d.weekly_locked.as_deref(), Some("weekly_limit"));
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        let result = parse_snapshot("not json");
        assert!(matches!(result, Err(UsageSourceError::Parse(_))));
    }

    #[test]
    fn malformed_reset_timestamp_becomes_none_not_an_error() {
        let json = r#"{
            "five_hour": {"utilization": 10.0, "resets_at": "not-a-timestamp"},
            "seven_day": {"utilization": 5.0, "resets_at": null},
            "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null, "utilization": null, "currency": null}
        }"#;
        let snapshot = parse_snapshot(json).unwrap();
        assert_eq!(snapshot.session.resets_at, None);
        assert_eq!(snapshot.weekly.resets_at, None);
    }

    #[test]
    fn an_unexpired_token_is_returned() {
        let json = credentials_expiring_at(noon() + chrono::Duration::hours(1));
        assert_eq!(parse_token(&json, noon()).unwrap(), "tok-123");
    }

    #[test]
    fn an_expired_token_is_a_credentials_error() {
        let json = credentials_expiring_at(noon() - chrono::Duration::seconds(1));
        let result = parse_token(&json, noon());
        assert!(matches!(result, Err(UsageSourceError::Credentials(_))));
    }

    #[test]
    fn a_token_without_an_expiry_is_trusted() {
        let json = r#"{"claudeAiOauth": {"accessToken": "tok-123"}}"#;
        assert_eq!(parse_token(json, noon()).unwrap(), "tok-123");
    }

    #[test]
    fn credentials_without_an_oauth_login_are_a_credentials_error() {
        let result = parse_token(r#"{"somethingElse": {}}"#, noon());
        assert!(matches!(result, Err(UsageSourceError::Credentials(_))));
    }

    #[tokio::test]
    async fn a_missing_credentials_file_fails_before_any_request() {
        let source = ApiUsageSource::new(CredentialsLocation::File(PathBuf::from(
            "/nonexistent/.credentials.json",
        )));
        let result = source.read().await;
        assert!(matches!(result, Err(UsageSourceError::Credentials(_))));
    }

    #[test]
    fn a_response_without_extra_usage_is_monthly_off() {
        let json = r#"{
            "five_hour": {"utilization": 1.0, "resets_at": null},
            "seven_day": {"utilization": 2.0, "resets_at": null}
        }"#;
        let snapshot = parse_snapshot(json).unwrap();
        assert_eq!(snapshot.session.percent, 1.0);
        assert!(!snapshot.monthly.enabled);
        assert_eq!(snapshot.monthly.percent, None);
    }

    /// Since 2026-11-14 the API answers `"five_hour": null` (no
    /// session window running), which used to fail the whole snapshot -
    /// every key went blank although the weekly window was there. A null
    /// or missing window reads as an idle one: 0% with no reset time.
    #[test]
    fn a_null_window_reads_as_idle_and_the_rest_still_parses() {
        let json = r#"{
            "five_hour": null,
            "seven_day": {"utilization": 78.0, "resets_at": "2026-11-19T06:00:00.463996+00:00",
                "limit_dollars": null, "used_dollars": null, "remaining_dollars": null,
                "locked_reason": null},
            "seven_day_opus": null,
            "extra_usage": {"is_enabled": false, "monthly_limit": null, "used_credits": null,
                "utilization": null, "currency": null},
            "limits": [{"kind": "weekly_all", "group": "weekly", "percent": 78,
                "severity": "warning", "resets_at": "2026-11-19T06:00:00.463996+00:00",
                "scope": null, "is_active": true}]
        }"#;
        let snapshot = parse_snapshot(json).unwrap();
        assert_eq!(snapshot.session.percent, 0.0);
        assert_eq!(snapshot.session.resets_at, None);
        assert_eq!(snapshot.details.session_locked, None);
        assert_eq!(snapshot.weekly.percent, 78.0);
        assert!(snapshot.weekly.resets_at.is_some());
        assert_eq!(snapshot.details.limits.len(), 1);

        for json in [
            r#"{"seven_day": {"utilization": 5.0, "resets_at": null}}"#,
            r#"{"five_hour": {"utilization": 5.0, "resets_at": null}, "seven_day": null}"#,
        ] {
            assert!(parse_snapshot(json).is_ok(), "{json}");
        }
        for json in [
            "{}",
            r#"{"five_hour": null, "seven_day": null}"#,
            r#"{"error": {"type": "x"}}"#,
        ] {
            assert!(
                matches!(parse_snapshot(json), Err(UsageSourceError::Parse(_))),
                "{json}"
            );
        }
    }

    /// The credentials file holds a refresh token that never expires;
    /// errors are logged, so a parse error must not quote the file.
    #[test]
    fn a_credentials_parse_error_does_not_echo_the_token() {
        for json in [
            r#"{"claudeAiOauth": "sk-ant-oat01-SECRET"}"#,
            r#"{"claudeAiOauth": {"accessToken": ["sk-ant-oat01-SECRET"]}}"#,
            r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-SECRET", "expiresAt": "SECRET"}}"#,
            r#"sk-ant-oat01-SECRET"#,
        ] {
            let err = parse_token(json, noon()).unwrap_err();
            assert!(matches!(err, UsageSourceError::Credentials(_)));
            assert!(!err.to_string().contains("SECRET"), "{err}");
        }
    }

    #[test]
    fn a_429_is_rate_limited_with_its_retry_after() {
        use reqwest::StatusCode;
        assert!(matches!(
            status_error(StatusCode::TOO_MANY_REQUESTS, Some("120")),
            UsageSourceError::RateLimited {
                retry_after_secs: Some(120)
            }
        ));
        // An HTTP-date Retry-After isn't used; the backoff still applies.
        assert!(matches!(
            status_error(
                StatusCode::TOO_MANY_REQUESTS,
                Some("Wed, 21 Oct 2026 07:28:00 GMT")
            ),
            UsageSourceError::RateLimited {
                retry_after_secs: None
            }
        ));
        assert!(matches!(
            status_error(StatusCode::FOUND, None),
            UsageSourceError::Request(ref m) if m.contains("302")
        ));
    }

    /// Hits the real endpoint with this machine's real Claude login - run by
    /// hand (`cargo test -- --ignored live_`) before a release to check the
    /// API still matches `parse_snapshot`, never in CI. Record the date and
    /// version of the last run in the vault's known-issues note.
    #[tokio::test]
    #[ignore]
    async fn live_read_against_the_real_api() {
        let snapshot = ApiUsageSource::default().read().await.unwrap();
        println!("{snapshot:?}");
        // The response shape is undocumented, so check the details still match.
        let d = &snapshot.details;
        assert!(
            !d.weekly_shares.is_empty(),
            "no seven_day_breakdown rows parsed"
        );
        for share in &d.weekly_shares {
            assert!(
                (0.0..=100.0).contains(&share.percent),
                "{} share out of range: {}",
                share.key,
                share.percent
            );
        }
        assert!(!d.limits.is_empty(), "no limits[] entries parsed");
        for limit in &d.limits {
            assert!(limit.severity.is_some(), "{} has no severity", limit.kind);
            assert!(
                limit.percent.is_some_and(|p| (0.0..=100.0).contains(&p)),
                "{} percent missing or out of range: {:?}",
                limit.kind,
                limit.percent
            );
        }
        for (name, window) in [("session", &snapshot.session), ("weekly", &snapshot.weekly)] {
            assert!(
                (0.0..=100.0).contains(&window.percent),
                "{name} percent out of range: {}",
                window.percent
            );
            // An idle window (0%) has no reset time; a used one must.
            assert!(
                window.resets_at.is_some() || window.percent == 0.0,
                "{name} is in use but has no reset time"
            );
        }
    }
}

#[cfg(test)]
mod keychain_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const JSON: &str = r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-secret"}}"#;

    /// A stand-in for `/usr/bin/security`: a shell script with `body`.
    fn fake_security(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("security");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Reads `location`, retrying while the fake script is "busy": another
    /// test spawning a process at the moment a script is written briefly
    /// holds its write handle (ETXTBSY). Only the test scripts are written;
    /// the real `/usr/bin/security` never is.
    async fn read(location: &CredentialsLocation) -> Result<String, UsageSourceError> {
        for _ in 0..50 {
            match location.read().await {
                Err(UsageSourceError::CredentialsStore(msg)) if msg.contains("busy") => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                other => return other,
            }
        }
        location.read().await
    }

    fn keychain(security: PathBuf, fallback: PathBuf) -> CredentialsLocation {
        CredentialsLocation::Keychain(Keychain {
            service: "Claude Code-credentials".into(),
            account: "jf".into(),
            security,
            fallback,
            timeout: Duration::from_millis(500),
        })
    }

    #[tokio::test]
    async fn keychain_success_returns_the_json() {
        let dir = tempfile::tempdir().unwrap();
        // Echo the arguments too, so a wrong call shape fails the match.
        let script = format!(
            r#"[ "$*" = "find-generic-password -a jf -s Claude Code-credentials -w" ] || exit 9
printf '%s\n' '{JSON}'"#
        );
        let location = keychain(fake_security(dir.path(), &script), dir.path().join("none"));
        assert_eq!(read(&location).await.unwrap(), JSON);
    }

    #[tokio::test]
    async fn keychain_not_found_falls_back_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".credentials.json");
        std::fs::write(&file, JSON).unwrap();
        let location = keychain(fake_security(dir.path(), "exit 44"), file);
        assert_eq!(read(&location).await.unwrap(), JSON);
    }

    #[tokio::test]
    async fn keychain_not_found_without_a_file_is_no_login() {
        let dir = tempfile::tempdir().unwrap();
        let location = keychain(
            fake_security(dir.path(), "exit 44"),
            dir.path().join("none"),
        );
        let Err(UsageSourceError::Credentials(msg)) = read(&location).await else {
            panic!("expected a Credentials error");
        };
        assert!(msg.contains("no Claude Code login"), "{msg}");
    }

    /// A Keychain that could not be read (locked, denied, `security`
    /// failing) is a store failure, backed off - not "no login", which is
    /// retried every 30 s and would repeat an unlock prompt.
    #[tokio::test]
    async fn keychain_failure_is_a_store_error_and_does_not_leak_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!("printf '%s' '{JSON}'; echo 'sk-ant-oat01-secret' >&2; exit 51");
        let location = keychain(fake_security(dir.path(), &script), dir.path().join("none"));
        let Err(UsageSourceError::CredentialsStore(msg)) = read(&location).await else {
            panic!("expected a CredentialsStore error");
        };
        assert!(msg.contains("51"), "{msg}");
        assert!(!msg.contains("secret") && !msg.contains("sk-ant"), "{msg}");
    }

    #[tokio::test]
    async fn keychain_killed_is_a_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let location = keychain(
            fake_security(dir.path(), "kill -9 $$"),
            dir.path().join("none"),
        );
        let Err(UsageSourceError::CredentialsStore(msg)) = read(&location).await else {
            panic!("expected a CredentialsStore error");
        };
        assert!(msg.contains("killed"), "{msg}");
    }

    #[tokio::test]
    async fn keychain_timeout_is_a_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let location = keychain(
            fake_security(dir.path(), "sleep 5"),
            dir.path().join("none"),
        );
        let started = std::time::Instant::now();
        let Err(UsageSourceError::CredentialsStore(msg)) = read(&location).await else {
            panic!("expected a CredentialsStore error");
        };
        assert!(msg.contains("timed out"), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_missing_security_tool_is_a_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let location = keychain(dir.path().join("no-such-tool"), dir.path().join("none"));
        assert!(matches!(
            read(&location).await,
            Err(UsageSourceError::CredentialsStore(_))
        ));
    }

    /// No Keychain item and a fallback file that is there but can't be
    /// read: the store failed, which is not the same as no login.
    #[tokio::test]
    async fn keychain_not_found_with_an_unreadable_file_is_a_store_error() {
        let dir = tempfile::tempdir().unwrap();
        // A directory stands in for an unreadable file (EISDIR), even as root.
        let fallback = dir.path().join("credentials-dir");
        std::fs::create_dir(&fallback).unwrap();
        let location = keychain(fake_security(dir.path(), "exit 44"), fallback);
        assert!(matches!(
            read(&location).await,
            Err(UsageSourceError::CredentialsStore(_))
        ));
    }

    /// The Linux store: a missing file is no login (retried soon); one
    /// that is there but can't be read is a store failure (backed off).
    #[tokio::test]
    async fn a_credentials_file_that_cannot_be_read_is_a_store_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = CredentialsLocation::File(dir.path().join(".credentials.json"));
        assert!(matches!(
            missing.read().await,
            Err(UsageSourceError::Credentials(_))
        ));
        let unreadable = CredentialsLocation::File(dir.path().to_path_buf());
        let Err(UsageSourceError::CredentialsStore(msg)) = unreadable.read().await else {
            panic!("expected a CredentialsStore error");
        };
        assert!(!msg.is_empty());
    }

    #[test]
    fn account_follows_claude_codes_rule() {
        // Claude Code: `process.env.USER || os.userInfo().username`, then
        // `claude-code-user` unless it is `^[a-zA-Z0-9._-]+$`.
        assert_eq!(
            keychain_account(Some("jf.ms-7_s"), Some("other")),
            "jf.ms-7_s"
        );
        assert_eq!(
            keychain_account(Some("Jane Doe"), Some("jane")),
            "claude-code-user"
        );
        assert_eq!(keychain_account(Some("joão"), None), "claude-code-user");
        // An empty or unset USER falls back to the login name, like Claude Code.
        assert_eq!(keychain_account(Some(""), Some("jf")), "jf");
        assert_eq!(keychain_account(None, Some("jf")), "jf");
        assert_eq!(keychain_account(None, Some("Jane Doe")), "claude-code-user");
        assert_eq!(keychain_account(None, None), "claude-code-user");
    }

    #[test]
    fn the_keychain_read_times_out_like_claude_code() {
        // A hung read holds up event handlers waiting on the cache, so it
        // must not wait longer than Claude Code's own 10 s.
        let k = keychain_default(Some("jf"), None);
        assert_eq!(k.timeout, Duration::from_secs(10));
        assert_eq!(k.account, "jf");
        assert_eq!(k.service, "Claude Code-credentials");
    }

    #[test]
    fn the_login_name_is_found() {
        assert!(login_name().is_some_and(|n| !n.is_empty()));
    }

    #[test]
    fn platform_default_matches_the_os() {
        let location = CredentialsLocation::platform_default();
        if cfg!(target_os = "macos") {
            let CredentialsLocation::Keychain(k) = location else {
                panic!("macOS reads the Keychain");
            };
            assert_eq!(k.service, "Claude Code-credentials");
            assert_eq!(k.security, PathBuf::from("/usr/bin/security"));
            assert!(k.fallback.ends_with(".claude/.credentials.json"));
        } else {
            assert!(
                matches!(location, CredentialsLocation::File(p) if p.ends_with(".claude/.credentials.json"))
            );
        }
    }
}

#[cfg(test)]
mod renewer_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const SECRET: &str = "sk-ant-oat01-FIXTURE-SECRET";

    fn credentials(expires_at: DateTime<Utc>, token: &str) -> String {
        format!(
            r#"{{"claudeAiOauth": {{"accessToken": "{token}", "refreshToken": "sk-ant-ort01-FIXTURE", "expiresAt": {}}}, "other": {{"kept": true}}}}"#,
            expires_at.timestamp_millis()
        )
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        /// A temp home whose credentials file holds an expired token.
        fn expired() -> Self {
            let f = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            let past = Utc::now() - chrono::Duration::hours(1);
            std::fs::write(f.credentials_path(), credentials(past, SECRET)).unwrap();
            f
        }

        fn home(&self) -> PathBuf {
            self.dir.path().to_path_buf()
        }

        fn credentials_path(&self) -> PathBuf {
            self.dir.path().join(".credentials.json")
        }

        fn runs_path(&self) -> PathBuf {
            self.dir.path().join("runs")
        }

        /// How many times the fake `claude` ran.
        fn runs(&self) -> usize {
            std::fs::read_to_string(self.runs_path())
                .map(|s| s.lines().count())
                .unwrap_or(0)
        }

        /// A fake `claude` in `<home>/<rel>` that logs its arguments and
        /// then runs `body`.
        fn claude_at(&self, rel: &str, body: &str) -> PathBuf {
            let path = self.dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n{body}\n",
                self.runs_path().display()
            );
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// A fake `claude` on `PATH` that renews the token like Claude
        /// Code does: a new access token with a later expiry.
        fn renewing_claude(&self) -> PathBuf {
            let future = Utc::now() + chrono::Duration::hours(8);
            let body = format!(
                "printf '%s' '{}' > '{}'",
                credentials(future, "sk-ant-oat01-RENEWED"),
                self.credentials_path().display()
            );
            self.claude_at("bin/claude", &body)
        }

        fn renewer(&self, path_dirs: &[PathBuf]) -> Renewer {
            let mut r = Renewer::new(
                Some(self.home()),
                Some(std::env::join_paths(path_dirs).unwrap()),
            );
            r.timeout = Duration::from_millis(1500);
            r
        }

        fn source(&self, renewer: Option<Renewer>) -> ApiUsageSource {
            let source = ApiUsageSource::new(CredentialsLocation::File(self.credentials_path()));
            match renewer {
                Some(r) => source.with_renewer(r),
                None => source,
            }
        }
    }

    /// `source.token()`, retrying while a fake script is "busy": another
    /// test spawning a process just as a script is written briefly holds
    /// its write handle (ETXTBSY).
    async fn token(source: &ApiUsageSource) -> Result<String, UsageSourceError> {
        for _ in 0..50 {
            match source.token().await {
                Err(UsageSourceError::Credentials(msg)) if msg.contains("busy") => {
                    if let Some(r) = &source.renewer {
                        *r.last_run.lock().unwrap() = None;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                other => return other,
            }
        }
        source.token().await
    }

    fn assert_no_secret(err: &UsageSourceError) {
        let text = format!("{err} {err:?}");
        assert!(!text.contains("FIXTURE"), "error leaks a token: {text}");
    }

    #[tokio::test]
    async fn an_expired_token_is_renewed_by_claude_and_read_again() {
        let f = Fixture::expired();
        let claude = f.renewing_claude();
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));

        assert_eq!(token(&source).await.unwrap(), "sk-ant-oat01-RENEWED");
        assert_eq!(f.runs(), 1);
        // The exact command: nothing that could start a session or a model call.
        let args = std::fs::read_to_string(f.runs_path()).unwrap();
        assert_eq!(args.trim(), "auth status --json");
    }

    #[tokio::test]
    async fn the_plugin_never_writes_the_credentials_itself() {
        let f = Fixture::expired();
        // `claude` succeeds but changes nothing.
        let claude = f.claude_at("bin/claude", "exit 0");
        let before = std::fs::read(f.credentials_path()).unwrap();
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));

        let err = token(&source).await.unwrap_err();
        assert!(err.to_string().contains("did not renew"), "{err}");
        assert!(err.to_string().contains("open Claude Code"), "{err}");
        assert_no_secret(&err);
        assert_eq!(std::fs::read(f.credentials_path()).unwrap(), before);
    }

    #[tokio::test]
    async fn an_unexpired_token_never_runs_claude() {
        let f = Fixture::expired();
        let future = Utc::now() + chrono::Duration::hours(1);
        std::fs::write(f.credentials_path(), credentials(future, SECRET)).unwrap();
        let claude = f.renewing_claude();
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));

        assert_eq!(token(&source).await.unwrap(), SECRET);
        assert_eq!(f.runs(), 0);
    }

    #[tokio::test]
    async fn a_failed_renewal_is_a_credentials_error_without_the_token() {
        let f = Fixture::expired();
        let claude = f.claude_at("bin/claude", "echo sk-ant-oat01-FIXTURE-OUTPUT; exit 3");
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));

        let err = token(&source).await.unwrap_err();
        assert!(matches!(err, UsageSourceError::Credentials(_)));
        assert!(err.to_string().contains("exited 3"), "{err}");
        assert!(err.to_string().contains("open Claude Code"), "{err}");
        assert_no_secret(&err);
    }

    #[tokio::test]
    async fn renewal_runs_at_most_once_per_cooldown() {
        let f = Fixture::expired();
        let claude = f.claude_at("bin/claude", "exit 1");
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));

        let first = token(&source).await.unwrap_err();
        let second = source.token().await.unwrap_err();
        assert!(first.to_string().contains("exited 1"), "{first}");
        // The cooldown repeats the last run's outcome, so the cache sees
        // one unchanged error.
        assert_eq!(second, first);
        assert_eq!(f.runs(), 1);

        // Once the cooldown has passed, it tries again.
        *source.renewer.as_ref().unwrap().last_run.lock().unwrap() =
            Some(Instant::now() - Duration::from_secs(11 * 60));
        token(&source).await.unwrap_err();
        assert_eq!(f.runs(), 2);
    }

    /// A login that stays expired while offline: the renewal's outcome and
    /// every cooled-down retry after it are one error, so the cache warns
    /// once - not twice per cooldown, as when the cooldown had a message
    /// of its own.
    #[tokio::test]
    async fn an_unrenewed_token_warns_once_across_a_cooldown() {
        use crate::source::cached::warns;
        let f = Fixture::expired();
        // `claude` succeeds but changes nothing.
        let claude = f.claude_at("bin/claude", "exit 0");
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));

        let first = token(&source).await.unwrap_err();
        assert!(first.to_string().contains("did not renew"), "{first}");
        assert!(warns(None, &first));
        let mut previous = first;
        for _ in 0..3 {
            let again = source.token().await.unwrap_err();
            assert!(!warns(Some(&previous), &again), "{previous} / {again}");
            previous = again;
        }
        // The next run after the cooldown ends the same way: still one.
        *source.renewer.as_ref().unwrap().last_run.lock().unwrap() =
            Some(Instant::now() - Duration::from_secs(11 * 60));
        let after = token(&source).await.unwrap_err();
        assert!(!warns(Some(&previous), &after), "{previous} / {after}");
        assert_eq!(f.runs(), 2);
    }

    /// A renewal that worked leaves no outcome to repeat: a token that has
    /// expired again within the cooldown says the renewer is waiting.
    #[tokio::test]
    async fn a_token_expiring_again_after_a_renewal_says_the_renewer_waits() {
        let f = Fixture::expired();
        let claude = f.renewing_claude();
        let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));
        token(&source).await.unwrap();

        let past = Utc::now() - chrono::Duration::hours(1);
        std::fs::write(f.credentials_path(), credentials(past, SECRET)).unwrap();
        let err = source.token().await.unwrap_err();
        assert!(
            err.to_string().contains("less than 10 minutes ago"),
            "{err}"
        );
        assert_eq!(f.runs(), 1);
    }

    #[tokio::test]
    async fn a_hung_claude_is_killed_at_the_timeout() {
        let f = Fixture::expired();
        let claude = f.claude_at("bin/claude", "sleep 30");
        let mut renewer = f.renewer(&[claude.parent().unwrap().into()]);
        renewer.timeout = Duration::from_millis(200);
        let source = f.source(Some(renewer));

        let started = Instant::now();
        let err = token(&source).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn without_claude_the_error_says_to_open_claude_code() {
        let f = Fixture::expired();
        let source = f.source(Some(f.renewer(&[f.home().join("empty")])));

        let err = token(&source).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "no usable Claude credentials: access token expired; open Claude Code to renew it"
        );
        assert_eq!(f.runs(), 0);
    }

    #[tokio::test]
    async fn without_a_renewer_an_expired_token_is_an_error() {
        let f = Fixture::expired();
        f.renewing_claude();
        let err = token(&f.source(None)).await.unwrap_err();
        assert!(err.to_string().contains("open Claude Code"), "{err}");
        assert_no_secret(&err);
        assert_eq!(f.runs(), 0);
    }

    #[tokio::test]
    async fn without_a_refresh_token_claude_is_not_run() {
        let f = Fixture::expired();
        let past = (Utc::now() - chrono::Duration::hours(1)).timestamp_millis();
        for oauth in [
            format!(r#"{{"accessToken": "{SECRET}", "expiresAt": {past}}}"#),
            // (Both tokens empty is a signed-out login - see below.)
            format!(r#"{{"accessToken": "{SECRET}", "refreshToken": 7, "expiresAt": {past}}}"#),
        ] {
            let json = format!(r#"{{"claudeAiOauth": {oauth}}}"#);
            std::fs::write(f.credentials_path(), json).unwrap();
            let claude = f.renewing_claude();
            let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));
            let err = token(&source).await.unwrap_err();
            assert!(err.to_string().contains("open Claude Code"), "{err}");
        }
        assert_eq!(f.runs(), 0);
    }

    /// What Claude Code 2.1.318 left on 2026-11-30 when its login hit its
    /// time limit: both tokens emptied, `expiresAt` 0. Opening Claude Code
    /// can't renew that - the user has to log in again - so the error says
    /// so, and an empty token is never sent (even without an expiry).
    #[tokio::test]
    async fn a_signed_out_login_says_to_log_in_again() {
        let f = Fixture::expired();
        for oauth in [
            r#"{"accessToken": "", "refreshToken": "", "expiresAt": 0, "loginEnded": "time_limit"}"#,
            r#"{"accessToken": "", "refreshToken": ""}"#,
            r#"{"accessToken": "  "}"#,
        ] {
            let json = format!(r#"{{"claudeAiOauth": {oauth}}}"#);
            std::fs::write(f.credentials_path(), json).unwrap();
            let claude = f.renewing_claude();
            let source = f.source(Some(f.renewer(&[claude.parent().unwrap().into()])));
            let err = token(&source).await.unwrap_err();
            assert!(matches!(err, UsageSourceError::Credentials(_)), "{oauth}");
            assert_eq!(
                err.to_string(),
                "no usable Claude credentials: Claude Code is signed out; run `claude` and log in with /login",
                "{oauth}"
            );
        }
        assert_eq!(f.runs(), 0);
    }

    #[tokio::test]
    async fn not_finding_claude_does_not_start_the_cooldown() {
        let f = Fixture::expired();
        let bin = f.home().join("bin");
        let source = f.source(Some(f.renewer(std::slice::from_ref(&bin))));
        token(&source).await.unwrap_err();
        // `claude` is installed afterwards: the next read uses it at once.
        f.renewing_claude();
        assert_eq!(token(&source).await.unwrap(), "sk-ant-oat01-RENEWED");
        assert_eq!(f.runs(), 1);
    }

    #[tokio::test]
    async fn a_timeout_kills_what_claude_started() {
        let f = Fixture::expired();
        let marker = f.home().join("grandchild-ran");
        // A grandchild that would write the marker if it outlived the kill.
        let body = format!("(sleep 1; touch '{}') &\nwait", marker.display());
        let claude = f.claude_at("bin/claude", &body);
        let mut renewer = f.renewer(&[claude.parent().unwrap().into()]);
        renewer.timeout = Duration::from_millis(200);
        let err = token(&f.source(Some(renewer))).await.unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !marker.exists(),
            "a process claude started outlived the timeout"
        );
    }

    #[test]
    fn claude_is_found_on_path_first_then_in_home() {
        let f = Fixture::expired();
        let local = f.claude_at(".local/bin/claude", "exit 0");
        let old = f.claude_at(".claude/local/claude", "exit 0");
        let on_path = f.claude_at("bin/claude", "exit 0");
        let bin = on_path.parent().unwrap().to_path_buf();

        assert_eq!(
            f.renewer(std::slice::from_ref(&bin)).claude(),
            Some(on_path)
        );
        // Relative PATH entries are skipped.
        assert_eq!(f.renewer(&["bin".into()]).claude(), Some(local.clone()));
        std::fs::remove_file(&local).unwrap();
        assert_eq!(f.renewer(&[]).claude(), Some(old.clone()));
        // A file that isn't executable doesn't count.
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(f.renewer(&[]).claude(), None);
        // Nor does a directory called claude, a relative home, or no home.
        std::fs::create_dir_all(f.home().join("dir/claude")).unwrap();
        assert_eq!(f.renewer(&[f.home().join("dir")]).claude(), None);
        let r = Renewer::new(Some(PathBuf::from("home")), None);
        assert_eq!(r.claude(), None);
        assert_eq!(Renewer::new(None, None).claude(), None);
    }
}

#[cfg(test)]
mod refused_token_tests {
    use super::*;
    use crate::source::cached::test_support::POLICY;
    use crate::source::cached::{CachedUsageSource, SharedUsage};
    use std::sync::Arc;

    const OLD: &str = "sk-ant-oat01-FIXTURE-OLD";
    const NEW: &str = "sk-ant-oat01-FIXTURE-NEW";
    const BODY: &str = r#"{"five_hour": {"utilization": 1.0, "resets_at": null},
        "seven_day": {"utilization": 2.0, "resets_at": null}}"#;

    /// Stands in for the API: records each token it was sent and answers
    /// `status` for the refused ones, 200 for the rest. No network.
    #[derive(Clone)]
    struct FakeApi {
        sent: Arc<Mutex<Vec<String>>>,
        refused: Arc<Mutex<Vec<String>>>,
        status: reqwest::StatusCode,
    }

    impl FakeApi {
        fn refusing(token: &str, status: reqwest::StatusCode) -> Self {
            Self::refusing_all(&[token], status)
        }

        fn refusing_all(tokens: &[&str], status: reqwest::StatusCode) -> Self {
            Self {
                sent: Arc::default(),
                refused: Arc::new(Mutex::new(tokens.iter().map(|t| t.to_string()).collect())),
                status,
            }
        }

        fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Transport for FakeApi {
        async fn get_usage(&self, token: &str) -> Result<String, UsageSourceError> {
            self.sent.lock().unwrap().push(token.to_string());
            if self.refused.lock().unwrap().iter().any(|t| t == token) {
                return Err(status_error(self.status, None));
            }
            Ok(BODY.to_string())
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn with_token(token: &str) -> Self {
            let f = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            f.store(token);
            f
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join(".credentials.json")
        }

        /// What Claude Code does when it stores a new login.
        fn store(&self, token: &str) {
            let expires = (Utc::now() + chrono::Duration::hours(8)).timestamp_millis();
            let json = format!(
                r#"{{"claudeAiOauth": {{"accessToken": "{token}", "refreshToken": "sk-ant-ort01-FIXTURE", "expiresAt": {expires}}}}}"#
            );
            std::fs::write(self.path(), json).unwrap();
        }

        fn source(&self, api: &FakeApi) -> ApiUsageSource {
            ApiUsageSource::with_transport(
                CredentialsLocation::File(self.path()),
                Box::new(api.clone()),
            )
        }
    }

    fn assert_no_token(err: &UsageSourceError) {
        let text = format!("{err} {err:?}");
        assert!(!text.contains("FIXTURE"), "error leaks a token: {text}");
    }

    /// Only a 401 says the token was refused. A 403 is as often a proxy,
    /// region or edge block as a token problem, so it is a failed request
    /// with the normal backoff, as are the other statuses.
    #[test]
    fn a_401_is_unauthorized_and_a_403_is_a_failed_request() {
        use reqwest::StatusCode;
        let err = status_error(StatusCode::UNAUTHORIZED, None);
        assert!(
            matches!(err, UsageSourceError::Unauthorized(ref m) if m.contains("401")),
            "{err:?}"
        );
        for status in [
            StatusCode::FORBIDDEN,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::NOT_FOUND,
        ] {
            assert!(
                matches!(status_error(status, None), UsageSourceError::Request(ref m) if m.contains(status.as_str())),
                "{status}"
            );
        }
    }

    /// The guard that keeps a short retry from hammering the shared rate
    /// limit: within `REFUSED_TOKEN_HOLD` of a 401 the same token is not
    /// sent again, and a new one is sent at once.
    #[tokio::test(start_paused = true)]
    async fn a_refused_token_is_held_back_and_a_changed_one_is_sent_at_once() {
        let f = Fixture::with_token(OLD);
        let api = FakeApi::refusing(OLD, reqwest::StatusCode::UNAUTHORIZED);
        let source = f.source(&api);

        let first = source.read().await.unwrap_err();
        assert!(
            matches!(first, UsageSourceError::Unauthorized(_)),
            "{first:?}"
        );
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(60)).await;
            let again = source.read().await.unwrap_err();
            assert!(
                matches!(again, UsageSourceError::Unauthorized(_)),
                "{again:?}"
            );
            assert_no_token(&again);
            // Every held read says the same, so the log warns once.
            assert_eq!(again.to_string(), first.to_string());
        }
        assert_eq!(api.sent(), [OLD], "the refused token was resent");

        f.store(NEW);
        source.read().await.unwrap();
        assert_eq!(api.sent(), [OLD, NEW]);
    }

    /// A one-off 401 must not block a token for good: through the cache,
    /// as wired in `main.rs`, the 30 s retries send nothing for 10 minutes,
    /// then the same token goes out once; a second 401 holds it another 10
    /// minutes. A dead token costs one request per 10 minutes - what the
    /// backoff cost before.
    #[tokio::test(start_paused = true)]
    async fn a_refused_token_is_sent_once_more_after_the_hold() {
        assert_eq!(REFUSED_TOKEN_HOLD, Duration::from_secs(10 * 60));
        let f = Fixture::with_token(OLD);
        let api = FakeApi::refusing(OLD, reqwest::StatusCode::UNAUTHORIZED);
        let cached = CachedUsageSource::new(f.source(&api), POLICY);

        cached.read().await.unwrap_err();
        for round in 1..=2 {
            // 19 short retries: 9.5 minutes, nothing sent.
            for _ in 0..19 {
                tokio::time::advance(Duration::from_secs(30)).await;
                cached.read().await.unwrap_err();
            }
            assert_eq!(api.sent().len(), round, "sent within the hold");
            // At 10 minutes the token goes out once more.
            tokio::time::advance(Duration::from_secs(30)).await;
            let err = cached.read().await.unwrap_err();
            assert!(matches!(err, UsageSourceError::Unauthorized(_)), "{err:?}");
            assert_eq!(api.sent().len(), round + 1);
        }

        // Accepted again (the account came back): no longer held.
        api.refused.lock().unwrap().clear();
        tokio::time::advance(REFUSED_TOKEN_HOLD).await;
        cached.read().await.unwrap();
        assert_eq!(api.sent().len(), 4);
    }

    /// An accepted token ends every hold: the login works, so a token
    /// refused before it (A, then B accepted, then A back) is sent at once.
    #[tokio::test(start_paused = true)]
    async fn an_accepted_token_clears_the_hold() {
        let f = Fixture::with_token(OLD);
        let api = FakeApi::refusing(OLD, reqwest::StatusCode::UNAUTHORIZED);
        let source = f.source(&api);

        source.read().await.unwrap_err();
        f.store(NEW);
        source.read().await.unwrap();
        api.refused.lock().unwrap().clear();
        tokio::time::advance(Duration::from_secs(30)).await;
        f.store(OLD);
        source.read().await.unwrap();
        assert_eq!(
            api.sent(),
            [OLD, NEW, OLD],
            "A was held after B was accepted"
        );
    }

    /// Two dead tokens taking turns in the store are each held: through the
    /// cache's 30 s retries, each goes out once per hold, not every time it
    /// comes back.
    #[tokio::test(start_paused = true)]
    async fn alternating_refused_tokens_are_each_sent_once_per_hold() {
        let f = Fixture::with_token(OLD);
        let api = FakeApi::refusing_all(&[OLD, NEW], reqwest::StatusCode::UNAUTHORIZED);
        let cached = CachedUsageSource::new(f.source(&api), POLICY);

        cached.read().await.unwrap_err();
        // 19 short retries (9.5 minutes), the store switching every time.
        for i in 0..19 {
            f.store(if i % 2 == 0 { NEW } else { OLD });
            tokio::time::advance(Duration::from_secs(30)).await;
            let err = cached.read().await.unwrap_err();
            assert!(matches!(err, UsageSourceError::Unauthorized(_)), "{err:?}");
        }
        assert_eq!(api.sent(), [OLD, NEW], "a held token was resent");
    }

    /// Only the last `REMEMBERED_REFUSALS` refusals are held: one more
    /// refused token forgets the oldest, which is then sent again.
    #[tokio::test(start_paused = true)]
    async fn only_the_last_few_refusals_are_held() {
        let tokens: Vec<String> = (0..=REMEMBERED_REFUSALS)
            .map(|i| format!("sk-ant-oat01-FIXTURE-{i}"))
            .collect();
        let refused: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let f = Fixture::with_token(refused[0]);
        let api = FakeApi::refusing_all(&refused, reqwest::StatusCode::UNAUTHORIZED);
        let source = f.source(&api);
        for token in &refused {
            f.store(token);
            source.read().await.unwrap_err();
        }
        assert_eq!(api.sent(), refused);

        // The newest are still held; the oldest was forgotten.
        for token in &refused[1..] {
            f.store(token);
            source.read().await.unwrap_err();
        }
        assert_eq!(api.sent().len(), refused.len());
        f.store(refused[0]);
        source.read().await.unwrap_err();
        assert_eq!(api.sent().last().map(String::as_str), Some(refused[0]));
    }

    /// A 403 says nothing about the token: it is backed off like any failed
    /// request (6 then 10 minutes in `main.rs`; 2 then 4 under the test
    /// policy) and the same token goes out on each attempt.
    #[tokio::test(start_paused = true)]
    async fn a_403_is_backed_off_and_does_not_hold_the_token_back() {
        let f = Fixture::with_token(OLD);
        let api = FakeApi::refusing(OLD, reqwest::StatusCode::FORBIDDEN);
        let cached = CachedUsageSource::new(f.source(&api), POLICY);

        let err = cached.read().await.unwrap_err();
        assert!(
            matches!(err, UsageSourceError::Request(ref m) if m.contains("403")),
            "{err:?}"
        );
        tokio::time::advance(Duration::from_secs(119)).await;
        cached.read().await.unwrap_err();
        assert_eq!(api.sent(), [OLD], "a 403 was retried before the backoff");
        tokio::time::advance(Duration::from_secs(1)).await;
        cached.read().await.unwrap_err();
        assert_eq!(api.sent(), [OLD, OLD]);
        tokio::time::advance(Duration::from_secs(239)).await;
        cached.read().await.unwrap_err();
        assert_eq!(api.sent(), [OLD, OLD]);
        tokio::time::advance(Duration::from_secs(1)).await;
        cached.read().await.unwrap_err();
        assert_eq!(api.sent(), [OLD, OLD, OLD]);
    }

    /// Through the cache, as wired in `main.rs`: the 30 s retries after a
    /// 401 send nothing while the token is the refused one, and the first
    /// retry after Claude Code stores a new one sends it.
    #[tokio::test(start_paused = true)]
    async fn a_changed_token_is_sent_on_the_next_short_retry() {
        let f = Fixture::with_token(OLD);
        let api = FakeApi::refusing(OLD, reqwest::StatusCode::UNAUTHORIZED);
        let cached = CachedUsageSource::new(f.source(&api), POLICY);

        cached.read().await.unwrap_err();
        for _ in 0..4 {
            tokio::time::advance(Duration::from_secs(30)).await;
            let err = cached.read().await.unwrap_err();
            assert!(matches!(err, UsageSourceError::Unauthorized(_)), "{err:?}");
        }
        assert_eq!(api.sent(), [OLD]);

        f.store(NEW);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(cached.read().await.unwrap().session.percent, 1.0);
        assert_eq!(api.sent(), [OLD, NEW]);
    }

    /// Only a 401 marks a token as refused: after a 403, a network failure
    /// or a 5xx the same token goes out again on the next attempt.
    #[tokio::test]
    async fn other_failures_do_not_hold_the_token_back() {
        for status in [
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let f = Fixture::with_token(OLD);
            let api = FakeApi::refusing(OLD, status);
            let source = f.source(&api);
            assert!(
                matches!(source.read().await, Err(UsageSourceError::Request(_))),
                "{status}"
            );
            source.read().await.unwrap_err();
            assert_eq!(api.sent(), [OLD, OLD], "{status}");
        }
    }
}
