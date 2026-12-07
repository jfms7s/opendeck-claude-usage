use super::{UsageSnapshot, UsageSource, UsageSourceError};
use async_trait::async_trait;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Arc, PoisonError};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

type Outcome = Result<UsageSnapshot, UsageSourceError>;

/// How often to ask, how long to wait before retrying, and how long a
/// last-good snapshot may stand in for a failing source. See
/// `CachedUsageSource`.
#[derive(Debug, Clone, Copy)]
pub struct CachePolicy {
    /// Time between requests after a success - and the base delay that
    /// doubles with each consecutive failure.
    pub min_interval: Duration,
    /// Each interval after a success is stretched or shrunk by up to this
    /// fraction at random, so this plugin's requests don't stay in lockstep
    /// with anything else polling the same per-account limit.
    pub jitter: f64,
    /// Upper bound on the doubling retry delay.
    pub max_backoff: Duration,
    /// How old the last successful snapshot may get while it's still shown
    /// in place of a failure. Past this, callers see the error instead.
    pub stale_after: Duration,
}

/// A `Retry-After` longer than this is treated as this - an hour without a
/// retry is already "no data" on every key.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// How soon a failure that `retries_soon` is tried again - so the keys
/// pick up a new login within about this long.
const SHORT_RETRY: Duration = Duration::from_secs(30);

/// Failures that waiting longer wouldn't help and retrying soon can't
/// cost a request the rate limit sees: a `Credentials` error (no usable
/// login) is raised before any request, and the API source holds back a
/// token that got `Unauthorized` (401) for `api::REFUSED_TOKEN_HOLD` - only
/// a new one goes out sooner. Neither counts towards the backoff. A
/// `CredentialsStore` failure is not one of them: a locked Keychain
/// retried every 30 s would repeat its unlock prompt.
fn retries_soon(error: &UsageSourceError) -> bool {
    matches!(
        error,
        UsageSourceError::Credentials(_) | UsageSourceError::Unauthorized(_)
    )
}

/// Whether a failure is logged as a warning, given the one before it
/// (`None` after a success). A short-retry failure warns only when it
/// differs from the one before - a signed-out login would otherwise warn
/// every 30 s; a backed-off failure always warns.
fn warns(previous: Option<&UsageSourceError>, error: &UsageSourceError) -> bool {
    !retries_soon(error) || previous != Some(error)
}

/// The usage data every action shares: reads go through one throttle, so
/// however many keys, dials and taps there are, the account's rate limit
/// (shared with Claude Code's own `/usage`) sees one client. Only
/// `CachedUsageSource` implements this, so an action can't be handed a raw,
/// unthrottled `ApiUsageSource` - that doesn't compile.
#[async_trait]
pub trait SharedUsage: Send + Sync {
    /// The current usage, fetching only when the throttle allows.
    async fn read(&self) -> Outcome;
    /// What `read` would hand out right now, without ever fetching or
    /// waiting for a fetch in progress; `None` before the first read
    /// finished. Applies the same staleness rule as `read`.
    fn peek(&self) -> Option<Outcome>;
}

/// Wraps a `UsageSource` and throttles it, all in memory - nothing is
/// persisted, so the cache lives and dies with the plugin process:
///
/// - After a success, the inner source isn't hit again for `min_interval`
///   (± `jitter`).
/// - After `n` consecutive failures (a 429 from the shared per-account
///   rate limit, a network blip, a 5xx), the next attempt waits
///   `min_interval * 2^n`, capped at `max_backoff` - or longer, if a 429
///   said `Retry-After`.
/// - A missing, signed-out or expired login, or a token refused with a 401
///   (`retries_soon`), is tried again after `SHORT_RETRY` instead and
///   doesn't count as a failure. A credentials store that could not be
///   read is backed off like a failed request.
/// - While failing, callers keep getting the last successful snapshot until
///   it's older than `stale_after`, so one rejected request doesn't flip
///   every key to "no data".
///
/// Cloning shares the cache: every action in the plugin reads one clone.
pub struct CachedUsageSource<S> {
    inner: Arc<Inner<S>>,
}

struct Inner<S> {
    source: S,
    policy: CachePolicy,
    /// Held across the inner read, so there is only ever one request in
    /// flight. A caller that finds it held is served from `served` at once
    /// and waits only when nothing is servable yet (before the first read
    /// finished); then it shares that request instead of firing its own.
    fetch: Mutex<Schedule>,
    /// What callers are served. Only briefly locked, never across an
    /// await, so `peek` never waits on a slow request.
    served: std::sync::Mutex<Served>,
}

#[derive(Default)]
struct Schedule {
    consecutive_failures: u32,
    /// `None` until the first read, which always goes to the source.
    next_attempt: Option<Instant>,
}

#[derive(Default)]
struct Served {
    last_good: Option<(Instant, UsageSnapshot)>,
    last_error: Option<UsageSourceError>,
}

impl Served {
    /// The last good snapshot while it's fresh enough, otherwise the most
    /// recent error; `None` before anything was read.
    fn outcome(&self, now: Instant, stale_after: Duration) -> Option<Outcome> {
        match (&self.last_good, &self.last_error) {
            (Some((at, snapshot)), _) if now.duration_since(*at) < stale_after => {
                Some(Ok(snapshot.clone()))
            }
            (_, Some(error)) => Some(Err(error.clone())),
            // A stale snapshot with no error recorded can't happen (a
            // snapshot only goes stale while attempts keep failing), but
            // serving it beats inventing an error.
            (Some((_, snapshot)), None) => Some(Ok(snapshot.clone())),
            (None, None) => None,
        }
    }
}

impl<S> Clone for CachedUsageSource<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S: UsageSource> CachedUsageSource<S> {
    pub fn new(source: S, policy: CachePolicy) -> Self {
        Self {
            inner: Arc::new(Inner {
                source,
                policy,
                fetch: Mutex::new(Schedule::default()),
                served: std::sync::Mutex::new(Served::default()),
            }),
        }
    }

    fn served(&self) -> std::sync::MutexGuard<'_, Served> {
        // Plain data, valid after any panic: keep serving it.
        self.inner
            .served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn backoff(policy: &CachePolicy, consecutive_failures: u32) -> Duration {
    // Saturating so a long outage can't overflow the shift or the multiply;
    // the cap kicks in long before either would matter.
    let factor = 1u32.checked_shl(consecutive_failures).unwrap_or(u32::MAX);
    policy
        .min_interval
        .saturating_mul(factor)
        .min(policy.max_backoff)
}

/// `base` stretched by `jitter * unit`, for `unit` in -1..=1.
fn jittered(base: Duration, jitter: f64, unit: f64) -> Duration {
    base.mul_f64((1.0 + jitter.clamp(0.0, 1.0) * unit.clamp(-1.0, 1.0)).max(0.0))
}

/// A random number in -1..=1. `RandomState` is randomly keyed per
/// instance, which is plenty for spreading out a poll.
fn random_unit() -> f64 {
    let bits = RandomState::new().hash_one(0u8);
    (bits as f64 / u64::MAX as f64) * 2.0 - 1.0
}

#[async_trait]
impl<S: UsageSource> SharedUsage for CachedUsageSource<S> {
    async fn read(&self) -> Outcome {
        let policy = &self.inner.policy;
        let mut schedule = match self.inner.fetch.try_lock() {
            Ok(schedule) => schedule,
            // Another read holds the lock - usually a fetch in flight. Don't
            // queue behind it while there's something to serve (KI-39); the
            // holder updates the cache. Only a cache with nothing in it
            // yet waits, and then shares that one request.
            Err(_) => {
                if let Some(outcome) = self.served().outcome(Instant::now(), policy.stale_after) {
                    return outcome;
                }
                self.inner.fetch.lock().await
            }
        };
        let now = Instant::now();
        if schedule.next_attempt.is_some_and(|at| now < at)
            && let Some(outcome) = self.served().outcome(now, policy.stale_after)
        {
            return outcome;
        }

        let result = self.inner.source.read().await;
        let mut served = self.served();
        match result {
            Ok(snapshot) => {
                served.last_good = Some((now, snapshot.clone()));
                served.last_error = None;
                schedule.consecutive_failures = 0;
                schedule.next_attempt =
                    Some(now + jittered(policy.min_interval, policy.jitter, random_unit()));
                Ok(snapshot)
            }
            Err(error) if retries_soon(&error) => {
                if warns(served.last_error.as_ref(), &error) {
                    log::warn!(
                        "usage fetch failed, retrying every {}s until it works: {error}",
                        SHORT_RETRY.as_secs()
                    );
                } else {
                    log::debug!("usage fetch failed again: {error}");
                }
                served.last_error = Some(error.clone());
                schedule.next_attempt = Some(now + SHORT_RETRY);
                served
                    .outcome(now, policy.stale_after)
                    .unwrap_or(Err(error))
            }
            Err(error) => {
                schedule.consecutive_failures += 1;
                let mut delay = backoff(policy, schedule.consecutive_failures);
                if let UsageSourceError::RateLimited {
                    retry_after_secs: Some(secs),
                } = &error
                {
                    delay = delay.max(Duration::from_secs(*secs).min(MAX_RETRY_AFTER));
                }
                log::warn!(
                    "usage fetch failed ({} in a row), retrying in {}s: {error}",
                    schedule.consecutive_failures,
                    delay.as_secs()
                );
                served.last_error = Some(error.clone());
                schedule.next_attempt = Some(now + delay);
                served
                    .outcome(now, policy.stale_after)
                    .unwrap_or(Err(error))
            }
        }
    }

    fn peek(&self) -> Option<Outcome> {
        self.served()
            .outcome(Instant::now(), self.inner.policy.stale_after)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A policy for tests: no jitter, so request times are exact.
    pub const POLICY: CachePolicy = CachePolicy {
        min_interval: Duration::from_secs(60),
        jitter: 0.0,
        max_backoff: Duration::from_secs(600),
        stale_after: Duration::from_secs(900),
    };

    /// `source` behind its own cache, for tests of anything that reads
    /// usage.
    pub fn shared(source: impl UsageSource + 'static) -> Arc<dyn SharedUsage> {
        Arc::new(CachedUsageSource::new(source, POLICY))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::POLICY;
    use super::*;
    use crate::source::{MonthlyUsage, WindowUsage};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    /// Counts reads (reporting the count as the session percent, so tests
    /// can tell which read a snapshot came from), fails every read while
    /// `fail` is set (with `error`, else a 429), and takes `delay` (virtual
    /// time) to answer.
    #[derive(Clone, Default)]
    struct Flaky {
        reads: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
        error: Arc<std::sync::Mutex<Option<UsageSourceError>>>,
        retry_after: Arc<AtomicU64>,
        delay_secs: Arc<AtomicU64>,
    }

    impl Flaky {
        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }

        fn set_failing(&self, fail: bool) {
            self.fail.store(fail, Ordering::SeqCst);
        }

        /// Fails every read with `error` from now on.
        fn fail_with(&self, error: UsageSourceError) {
            *self.error.lock().unwrap() = Some(error);
            self.set_failing(true);
        }
    }

    #[async_trait]
    impl UsageSource for Flaky {
        async fn read(&self) -> Outcome {
            let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            let delay = self.delay_secs.load(Ordering::SeqCst);
            if delay > 0 {
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            if self.fail.load(Ordering::SeqCst) {
                if let Some(error) = self.error.lock().unwrap().clone() {
                    return Err(error);
                }
                let retry_after = self.retry_after.load(Ordering::SeqCst);
                return Err(UsageSourceError::RateLimited {
                    retry_after_secs: (retry_after > 0).then_some(retry_after),
                });
            }
            Ok(UsageSnapshot {
                session: WindowUsage {
                    percent: n as f64,
                    resets_at: None,
                },
                weekly: WindowUsage {
                    percent: 0.0,
                    resets_at: None,
                },
                monthly: MonthlyUsage {
                    enabled: false,
                    percent: None,
                    used_dollars: None,
                    limit_dollars: None,
                },
                details: Default::default(),
            })
        }
    }

    fn cached() -> (CachedUsageSource<Flaky>, Flaky) {
        let flaky = Flaky::default();
        (CachedUsageSource::new(flaky.clone(), POLICY), flaky)
    }

    async fn advance_secs(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reads_within_the_interval_reuse_the_cached_snapshot() {
        let (cached, flaky) = cached();
        let first = cached.read().await.unwrap();
        advance_secs(59).await;
        let second = cached.read().await.unwrap();

        assert_eq!(flaky.reads(), 1);
        assert_eq!(first, second);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_after_the_interval_hits_the_source_again() {
        let (cached, flaky) = cached();
        cached.read().await.unwrap();
        advance_secs(60).await;
        let second = cached.read().await.unwrap();

        assert_eq!(flaky.reads(), 2);
        assert_eq!(second.session.percent, 2.0);
    }

    #[tokio::test(start_paused = true)]
    async fn clones_share_one_cache() {
        let (cached, flaky) = cached();
        let other = cached.clone();
        cached.read().await.unwrap();
        other.read().await.unwrap();

        assert_eq!(flaky.reads(), 1);
    }

    /// The single-flight promise: callers that all find the cache expired
    /// while one request is in flight wait for it instead of each sending
    /// their own (removing the lock around the inner read fails this).
    #[tokio::test(start_paused = true)]
    async fn concurrent_reads_share_one_request() {
        let (cached, flaky) = cached();
        flaky.delay_secs.store(5, Ordering::SeqCst);
        let reads: Vec<_> = (0..5)
            .map(|_| {
                let cached = cached.clone();
                tokio::spawn(async move { cached.read().await })
            })
            .collect();
        for read in reads {
            assert_eq!(read.await.unwrap().unwrap().session.percent, 1.0);
        }
        assert_eq!(flaky.reads(), 1);
    }

    /// KI-39: a read that lands while a fetch is in flight is served the
    /// cached snapshot at once instead of waiting for the fetch.
    #[tokio::test(start_paused = true)]
    async fn a_read_during_a_fetch_serves_the_cached_snapshot_without_waiting() {
        let (cached, flaky) = cached();
        cached.read().await.unwrap(); // percent 1.0
        advance_secs(60).await;
        flaky.delay_secs.store(5, Ordering::SeqCst);
        let fetching = tokio::spawn({
            let cached = cached.clone();
            async move { cached.read().await }
        });
        tokio::task::yield_now().await; // the spawned read takes the lock and starts fetching
        assert_eq!(flaky.reads(), 2);

        let served = tokio::time::timeout(Duration::from_millis(1), cached.read())
            .await
            .expect("waited for the in-flight fetch")
            .unwrap();
        assert_eq!(served.session.percent, 1.0);

        assert_eq!(fetching.await.unwrap().unwrap().session.percent, 2.0);
        assert_eq!(
            flaky.reads(),
            2,
            "the waiting reader started no fetch of its own"
        );
        assert_eq!(cached.read().await.unwrap().session.percent, 2.0);
        assert_eq!(flaky.reads(), 2);
    }

    /// With only an error recorded, a reader during a retry gets that error
    /// at once.
    #[tokio::test(start_paused = true)]
    async fn a_read_during_a_retry_serves_the_recorded_error_without_waiting() {
        let (cached, flaky) = cached();
        flaky.set_failing(true);
        cached.read().await.unwrap_err(); // failure 1 -> next attempt in 120s
        advance_secs(120).await;
        flaky.delay_secs.store(5, Ordering::SeqCst);
        let retrying = tokio::spawn({
            let cached = cached.clone();
            async move { cached.read().await }
        });
        tokio::task::yield_now().await;
        assert_eq!(flaky.reads(), 2);

        let served = tokio::time::timeout(Duration::from_millis(1), cached.read())
            .await
            .expect("waited for the in-flight retry");
        assert!(matches!(served, Err(UsageSourceError::RateLimited { .. })));

        retrying.await.unwrap().unwrap_err();
        assert_eq!(flaky.reads(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_with_nothing_cached_is_an_error_and_is_not_retried_immediately() {
        let (cached, flaky) = cached();
        flaky.set_failing(true);
        assert!(cached.read().await.is_err());
        assert!(cached.read().await.is_err());

        assert_eq!(flaky.reads(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_keeps_serving_the_last_good_snapshot() {
        let (cached, flaky) = cached();
        cached.read().await.unwrap();
        flaky.set_failing(true);
        advance_secs(60).await;

        let served = cached.read().await.unwrap();
        assert_eq!(flaky.reads(), 2);
        assert_eq!(served.session.percent, 1.0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_retry_delay_doubles_with_each_consecutive_failure() {
        let (cached, flaky) = cached();
        flaky.set_failing(true);
        cached.read().await.unwrap_err(); // failure 1 -> next attempt in 120s

        advance_secs(119).await;
        let _ = cached.read().await;
        assert_eq!(flaky.reads(), 1);
        advance_secs(1).await;
        let _ = cached.read().await; // failure 2 -> next attempt in 240s
        assert_eq!(flaky.reads(), 2);

        advance_secs(239).await;
        let _ = cached.read().await;
        assert_eq!(flaky.reads(), 2);
        advance_secs(1).await;
        let _ = cached.read().await;
        assert_eq!(flaky.reads(), 3);
    }

    fn credentials_error() -> UsageSourceError {
        UsageSourceError::Credentials("Claude Code is signed out".to_string())
    }

    fn consecutive_failures(cached: &CachedUsageSource<Flaky>) -> u32 {
        cached.inner.fetch.try_lock().unwrap().consecutive_failures
    }

    /// A credentials error is raised before any request, so backing it off
    /// protects nothing: once the user logs in again, the next read 30 s
    /// later picks the login up.
    #[tokio::test(start_paused = true)]
    async fn a_credentials_error_is_retried_in_30_seconds_not_backed_off() {
        let (cached, flaky) = cached();
        flaky.fail_with(credentials_error());
        cached.read().await.unwrap_err();
        assert_eq!(consecutive_failures(&cached), 0);

        advance_secs(29).await;
        cached.read().await.unwrap_err();
        assert_eq!(flaky.reads(), 1, "retried before 30s");
        advance_secs(1).await;
        flaky.set_failing(false);
        cached.read().await.unwrap();
        assert_eq!(flaky.reads(), 2);
        assert_eq!(SHORT_RETRY, Duration::from_secs(30));
    }

    /// A credentials error between network failures doesn't count as one:
    /// the backoff carries on from where the network failures left it.
    #[tokio::test(start_paused = true)]
    async fn a_credentials_error_leaves_the_failure_count_alone() {
        let (cached, flaky) = cached();
        flaky.fail_with(UsageSourceError::Request("offline".to_string()));
        cached.read().await.unwrap_err(); // failure 1 -> next attempt in 120s
        advance_secs(120).await;
        flaky.fail_with(credentials_error());
        cached.read().await.unwrap_err(); // still 1 -> next attempt in 30s
        assert_eq!(consecutive_failures(&cached), 1);
        assert_eq!(flaky.reads(), 2);

        advance_secs(30).await;
        flaky.fail_with(UsageSourceError::Request("offline".to_string()));
        cached.read().await.unwrap_err(); // failure 2 -> next attempt in 240s
        assert_eq!(consecutive_failures(&cached), 2);
        advance_secs(239).await;
        cached.read().await.unwrap_err();
        assert_eq!(flaky.reads(), 3);
        advance_secs(1).await;
        cached.read().await.unwrap_err();
        assert_eq!(flaky.reads(), 4);
    }

    /// The last good snapshot still stands in for a credentials error,
    /// exactly as for any other failure.
    #[tokio::test(start_paused = true)]
    async fn a_credentials_error_keeps_serving_the_last_good_snapshot() {
        let (cached, flaky) = cached();
        cached.read().await.unwrap();
        advance_secs(60).await;
        flaky.fail_with(credentials_error());
        assert_eq!(cached.read().await.unwrap().session.percent, 1.0);
        assert!(matches!(
            cached.served().last_error,
            Some(UsageSourceError::Credentials(_))
        ));
    }

    /// The API source holds a refused token back for 10 minutes, so a 401
    /// can retry as soon as a credentials error: only a new token goes out
    /// sooner.
    #[tokio::test(start_paused = true)]
    async fn an_unauthorized_error_is_retried_in_30_seconds() {
        let (cached, flaky) = cached();
        flaky.fail_with(UsageSourceError::Unauthorized("HTTP 401".to_string()));
        cached.read().await.unwrap_err();
        assert_eq!(consecutive_failures(&cached), 0);
        advance_secs(29).await;
        cached.read().await.unwrap_err();
        assert_eq!(flaky.reads(), 1);
        advance_secs(1).await;
        cached.read().await.unwrap_err();
        assert_eq!(flaky.reads(), 2);
    }

    /// Network errors, 5xx, a 403 (often a proxy or region block, not the
    /// token), parse errors and a credentials store that could not be read
    /// keep the doubling backoff. A locked Keychain retried every 30 s
    /// would raise an unlock prompt about every minute.
    #[tokio::test(start_paused = true)]
    async fn request_parse_and_store_errors_still_get_the_full_backoff() {
        for error in [
            UsageSourceError::Request("connection refused".to_string()),
            UsageSourceError::Request("HTTP 503 Service Unavailable".to_string()),
            UsageSourceError::Request("HTTP 403 Forbidden".to_string()),
            UsageSourceError::Parse("expected value".to_string()),
            UsageSourceError::CredentialsStore("Keychain read timed out".to_string()),
            UsageSourceError::CredentialsStore("permission denied".to_string()),
        ] {
            let (cached, flaky) = cached();
            flaky.fail_with(error.clone());
            cached.read().await.unwrap_err(); // failure 1 -> next attempt in 120s
            advance_secs(119).await;
            cached.read().await.unwrap_err();
            assert_eq!(flaky.reads(), 1, "{error}");
            advance_secs(1).await;
            cached.read().await.unwrap_err(); // failure 2 -> next attempt in 240s
            advance_secs(239).await;
            cached.read().await.unwrap_err();
            assert_eq!(flaky.reads(), 2, "{error}");
            advance_secs(1).await;
            cached.read().await.unwrap_err();
            assert_eq!(flaky.reads(), 3, "{error}");
            assert_eq!(consecutive_failures(&cached), 3, "{error}");
        }
    }

    /// A short-retry failure warns once per run of the same error - a
    /// signed-out login would otherwise warn every 30 s; a backed-off one
    /// warns every time, as before.
    #[test]
    fn repeated_local_errors_warn_only_the_first_time() {
        let credentials = credentials_error();
        let other_credentials = UsageSourceError::Credentials("access token expired".to_string());
        let unauthorized = UsageSourceError::Unauthorized("HTTP 401".to_string());
        let request = UsageSourceError::Request("offline".to_string());
        let store = UsageSourceError::CredentialsStore("Keychain read timed out".to_string());

        // The first in a row (after a success: nothing recorded) warns.
        assert!(warns(None, &credentials));
        assert!(warns(None, &unauthorized));
        // The same error again doesn't.
        assert!(!warns(Some(&credentials), &credentials));
        assert!(!warns(Some(&unauthorized), &unauthorized));
        // A new message of the same kind (signed out -> expired) does.
        assert!(warns(Some(&credentials), &other_credentials));
        // A store failure is backed off, so it always warns.
        assert!(warns(Some(&store), &store));
        // A different error before it starts a new run.
        assert!(warns(Some(&request), &credentials));
        assert!(warns(Some(&unauthorized), &credentials));
        assert!(warns(Some(&credentials), &unauthorized));
        // Backed-off failures always warn.
        assert!(warns(Some(&request), &request));
        assert!(warns(Some(&credentials), &request));
    }

    #[test]
    fn the_retry_delay_is_capped() {
        assert_eq!(backoff(&POLICY, 1), Duration::from_secs(120));
        assert_eq!(backoff(&POLICY, 4), Duration::from_secs(600));
        assert_eq!(backoff(&POLICY, 64), Duration::from_secs(600));
    }

    /// A 429's `Retry-After` beyond the backoff is honoured.
    #[tokio::test(start_paused = true)]
    async fn a_retry_after_longer_than_the_backoff_is_waited_out() {
        let (cached, flaky) = cached();
        flaky.set_failing(true);
        flaky.retry_after.store(1800, Ordering::SeqCst);
        cached.read().await.unwrap_err();
        advance_secs(1799).await;
        let _ = cached.read().await;
        assert_eq!(flaky.reads(), 1);
        advance_secs(1).await;
        let _ = cached.read().await;
        assert_eq!(flaky.reads(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_resets_the_backoff() {
        let (cached, flaky) = cached();
        flaky.set_failing(true);
        cached.read().await.unwrap_err();
        advance_secs(120).await;
        flaky.set_failing(false);
        cached.read().await.unwrap();

        // Back to the plain interval, not the 240s a third failure would get.
        advance_secs(60).await;
        cached.read().await.unwrap();
        assert_eq!(flaky.reads(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_snapshot_older_than_stale_after_gives_way_to_the_error() {
        let (cached, flaky) = cached();
        cached.read().await.unwrap();
        flaky.set_failing(true);
        advance_secs(60).await;
        assert!(cached.read().await.is_ok()); // failure 1, snapshot 60s old

        advance_secs(900 - 60).await;
        assert!(matches!(
            cached.read().await,
            Err(UsageSourceError::RateLimited { .. })
        ));
    }

    /// `peek` follows the same staleness rule as `read`, never fetches -
    /// and so a key drawn on appear can't show numbers `read` would no
    /// longer serve.
    #[tokio::test(start_paused = true)]
    async fn peek_never_fetches_and_expires_like_read() {
        let (cached, flaky) = cached();
        assert!(cached.peek().is_none());
        cached.read().await.unwrap();
        flaky.set_failing(true);
        advance_secs(60).await;
        cached.read().await.unwrap(); // failure 1; snapshot still fresh
        assert!(cached.peek().unwrap().is_ok());
        advance_secs(900).await;
        assert!(cached.peek().unwrap().is_err());
        assert_eq!(flaky.reads(), 2);
    }

    #[test]
    fn jitter_stretches_the_interval_by_at_most_its_fraction() {
        let base = Duration::from_secs(200);
        assert_eq!(jittered(base, 0.1, -1.0), Duration::from_secs(180));
        assert_eq!(jittered(base, 0.1, 0.0), base);
        assert_eq!(jittered(base, 0.1, 1.0), Duration::from_secs(220));
        assert_eq!(jittered(base, 0.0, 1.0), base);
        for _ in 0..100 {
            let unit = random_unit();
            assert!((-1.0..=1.0).contains(&unit), "{unit}");
        }
    }
}
