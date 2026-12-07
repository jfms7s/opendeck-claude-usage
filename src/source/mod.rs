pub mod api;
pub mod cached;
pub mod logs;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq)]
pub struct WindowUsage {
    pub percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

/// `extra_usage` (pay-as-you-go spend against a monthly cap). Parsed and
/// recorded in the history file, but no key shows it: the Monthly window
/// option was cut (its dollar scaling could never be verified).
#[derive(Debug, Clone, PartialEq)]
pub struct MonthlyUsage {
    pub enabled: bool,
    pub percent: Option<f64>,
    pub used_dollars: Option<f64>,
    pub limit_dollars: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageSnapshot {
    pub session: WindowUsage,
    pub weekly: WindowUsage,
    pub monthly: MonthlyUsage,
    pub details: UsageDetails,
}

/// The rest of what the usage response carries, beyond the windows the
/// keys draw. All of it is optional in the (undocumented) response: when
/// a part is missing or has an unexpected shape it is simply empty, and
/// the windows still parse (see the vault spec
/// `2026-11-01-usage-details-design`). Weekly by Surface draws
/// `weekly_shares`; the lock reasons turn a window's countdown into
/// `locked`; `limits` is parsed but not shown.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageDetails {
    /// `seven_day_breakdown.rows`: each surface's share of the weekly
    /// limit, in the response's order. Shares, not parts of the weekly
    /// figure: they need not add up to it.
    pub weekly_shares: Vec<SurfaceShare>,
    /// `limits[]`: Anthropic's own reading of each limit.
    pub limits: Vec<Limit>,
    /// `five_hour.locked_reason` / `seven_day.locked_reason`, when locked.
    pub session_locked: Option<String>,
    pub weekly_locked: Option<String>,
}

/// One row of the weekly breakdown, e.g. `claude_code` / "Claude Code".
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceShare {
    pub key: String,
    pub name: String,
    pub percent: f64,
}

/// One `limits[]` entry, e.g. kind `weekly_all`, group `weekly`.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub kind: String,
    pub group: Option<String>,
    pub percent: Option<f64>,
    /// As sent (seen: `critical`); not mapped to a `level::Level`.
    pub severity: Option<String>,
    pub resets_at: Option<DateTime<Utc>>,
    pub is_active: bool,
}

/// Which part of a `UsageSnapshot` a given key or dial is configured to
/// show - lives here (not in an action module) so the pure display modules
/// can render from it without depending on any action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowKind {
    #[default]
    Session,
    Weekly,
}

/// Errors carry only their message (not the underlying `io::Error` /
/// `reqwest::Error`), so they're `Clone` - `CachedUsageSource` hands the
/// same failed outcome to every caller within its throttle window instead
/// of re-requesting on each one.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum UsageSourceError {
    /// There is no usable login right now: no credentials file or Keychain
    /// item, signed out, unparseable, or expired and not renewed. Raised
    /// before any request, so the cache retries it soon.
    #[error("no usable Claude credentials: {0}")]
    Credentials(String),
    /// The credentials store could not be read: `security` failed, timed
    /// out or was killed, or the file is there but can't be read. Backed
    /// off like a failed request - retrying a locked Keychain every 30 s
    /// would repeat its unlock prompt.
    #[error("could not read Claude credentials: {0}")]
    CredentialsStore(String),
    /// Anything else that failed the request, including a 403 (often a
    /// proxy, region or edge block rather than the token).
    #[error("usage request failed: {0}")]
    Request(String),
    /// HTTP 401: the access token was refused (rotated between the read
    /// and the request, or revoked). The same token is then held back for
    /// 10 minutes or until the stored one changes (`api::RefusedToken`).
    /// The message carries only the status, never the token.
    #[error("usage request refused the access token: {0}")]
    Unauthorized(String),
    /// HTTP 429 - the per-account limit shared with Claude Code's own
    /// `/usage`. `retry_after_secs` is the response's `Retry-After`, if any.
    #[error("usage request rate-limited (HTTP 429){}", retry_after_secs.map(|s| format!(", retry after {s}s")).unwrap_or_default())]
    RateLimited { retry_after_secs: Option<u64> },
    #[error("failed to parse usage response: {0}")]
    Parse(String),
}

#[async_trait]
pub trait UsageSource: Send + Sync {
    async fn read(&self) -> Result<UsageSnapshot, UsageSourceError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AlwaysFails;

    #[async_trait]
    impl UsageSource for AlwaysFails {
        async fn read(&self) -> Result<UsageSnapshot, UsageSourceError> {
            Err(UsageSourceError::Request("offline".to_string()))
        }
    }

    #[tokio::test]
    async fn trait_object_is_usable_through_a_dyn_reference() {
        let source: Box<dyn UsageSource> = Box::new(AlwaysFails);
        let result = source.read().await;
        assert!(matches!(result, Err(UsageSourceError::Request(_))));
    }

    #[test]
    fn window_kind_defaults_to_session() {
        assert_eq!(WindowKind::default(), WindowKind::Session);
    }
}
