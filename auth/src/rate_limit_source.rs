//! Bridge from the subscription usage endpoint to the LLM retry loop.
//!
//! `llm-rs` cannot query this endpoint itself: it has no knowledge of OAuth
//! tokens or subscription plans, and it must not depend on this crate. It only
//! defines the [`RateLimitResetSource`] trait that a provider accepts as a
//! fallback when a failing response carries no reset hint, and as the source of
//! the session token usage limit waits.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use llm_rs::llm::{RateLimitResetSource, UsageLimitWait};
use parking_lot::Mutex;

use crate::{OAuthTokenManager, RateLimitSnapshot, TokenLimit, rounded_percent};

#[cfg(test)]
#[path = "rate_limit_source_tests.rs"]
mod rate_limit_source_tests;

/// How long a lookup that produced a blocking reset time is reused.
const CACHE_TTL: Duration = Duration::from_secs(30);

/// Lookups that produced no blocking reset are reused only briefly: a stale
/// negative answer would send the next rate-limited request down the
/// short-backoff path even though the endpoint had a reset time by then.
const UNKNOWN_CACHE_TTL: Duration = Duration::from_secs(5);

/// How long a lookup is reused by the token limit check. Matches the 5-minute
/// display poll in the server, so a limit check between two polls reuses the
/// lookup of the poll.
const USAGE_CACHE_TTL: Duration = Duration::from_secs(300);

/// Upper bound on a single lookup, so a hanging request cannot stall a retry
/// loop or a request that is about to be sent.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// What reads the cached snapshot, which sets how long an entry stays fresh.
#[derive(Clone, Copy)]
enum CacheUse {
    /// A provider rate-limit retry: a lookup without a blocking reset must
    /// refresh quickly.
    Retry,
    /// The usage text for the status line and the token limit check.
    Usage,
}

/// A lookup result and when it was made. `None` means the lookup failed or
/// found no usage data.
struct CachedSnapshot {
    snapshot: Option<RateLimitSnapshot>,
    looked_up_at: Instant,
}

impl CachedSnapshot {
    /// Whether this answer is still within its time to live. A retry lookup
    /// that reports a blocking reset is reused longer than one that reports
    /// none; a usage lookup is reused for [`USAGE_CACHE_TTL`] either way.
    fn is_fresh(&self, use_case: CacheUse, now: Instant) -> bool {
        let ttl = match use_case {
            CacheUse::Usage => USAGE_CACHE_TTL,
            CacheUse::Retry => match &self.snapshot {
                Some(snapshot) if snapshot.blocking_reset_at(Utc::now()).is_some() => CACHE_TTL,
                _ => UNKNOWN_CACHE_TTL,
            },
        };
        now.duration_since(self.looked_up_at) < ttl
    }
}

/// The subscription usage of the session: one cache of the usage endpoint
/// shared by the display poll and the rate-limit source, with the session token
/// usage limit.
///
/// All clones share one cache, one lookup slot, and one limit. The display poll
/// queries the endpoint every 5 minutes and forces a new lookup. The token
/// limit check reuses the lookup of the poll between two polls, forces a new
/// lookup after a limit wait, and joins a lookup that is already in flight. A
/// lookup in flight is therefore shared by every caller, and the endpoint
/// receives one request at a time.
#[derive(Clone)]
pub struct SessionUsage {
    token_manager: Arc<dyn OAuthTokenManager>,
    cached: Arc<Mutex<Option<CachedSnapshot>>>,
    lookup_lock: Arc<tokio::sync::Mutex<()>>,
    limit: TokenLimit,
}

impl SessionUsage {
    /// Usage cache over `token_manager`, with an empty cache and no limit.
    pub fn new(token_manager: Arc<dyn OAuthTokenManager>) -> Self {
        Self {
            token_manager,
            cached: Arc::new(Mutex::new(None)),
            lookup_lock: Arc::new(tokio::sync::Mutex::new(())),
            limit: TokenLimit::default(),
        }
    }

    /// The usage text for the status line, or `None` when the lookup failed or
    /// reports no usage data. The status line poll forces a new lookup every
    /// 5 minutes.
    pub async fn formatted_usage(&self) -> Option<String> {
        let snapshot = self.lookup(CacheUse::Usage, true).await?;
        Some(self.token_manager.format_usage(&snapshot))
    }

    /// A reset source that reads this cache, with the session token usage
    /// limit handle of this session.
    pub fn rate_limit_source_with_limit(&self) -> (Arc<dyn RateLimitResetSource>, TokenLimit) {
        let source = Arc::new(UsageRateLimitSource {
            usage: self.clone(),
        });
        (source, self.limit.clone())
    }

    /// The cached answer, if it is still within its time to live.
    fn cached(&self, use_case: CacheUse) -> Option<Option<RateLimitSnapshot>> {
        let cached = self.cached.lock();
        let entry = cached.as_ref()?;
        entry
            .is_fresh(use_case, Instant::now())
            .then(|| entry.snapshot.clone())
    }

    /// The cached answer when a lookup finished at or after `since`: a lookup
    /// that completed while this caller waited on the lookup lock.
    fn cached_since(&self, since: Instant) -> Option<Option<RateLimitSnapshot>> {
        let cached = self.cached.lock();
        let entry = cached.as_ref()?;
        (entry.looked_up_at >= since).then(|| entry.snapshot.clone())
    }

    /// The usage snapshot. `fresh` skips the cache and replaces it with a new
    /// lookup. A lookup in flight is shared by all callers: a caller that
    /// waits on the lookup lock while another lookup runs reuses the answer of
    /// that lookup instead of querying the endpoint again.
    async fn lookup(&self, use_case: CacheUse, fresh: bool) -> Option<RateLimitSnapshot> {
        if !fresh && let Some(cached) = self.cached(use_case) {
            return cached;
        }

        let wait_started = Instant::now();
        // The lookup guard is held across the request on purpose: it makes
        // parallel callers share one lookup instead of querying the endpoint
        // at the same time.
        let _guard = self.lookup_lock.lock().await;
        if let Some(cached) = self.cached_since(wait_started) {
            return cached;
        }

        let snapshot = self.query().await;

        // The cache guard is held only around the copy, never across the
        // request.
        *self.cached.lock() = Some(CachedSnapshot {
            snapshot: snapshot.clone(),
            looked_up_at: Instant::now(),
        });
        snapshot
    }

    /// Read the usage endpoint, bounded by [`LOOKUP_TIMEOUT`].
    async fn query(&self) -> Option<RateLimitSnapshot> {
        let lookup = self.token_manager.fetch_rate_limit_snapshot();
        match tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => {
                tracing::warn!(%error, "subscription usage lookup failed");
                None
            }
            Err(_) => {
                tracing::warn!(
                    timeout_secs = LOOKUP_TIMEOUT.as_secs(),
                    "subscription usage lookup timed out"
                );
                None
            }
        }
    }
}

/// The subscription usage endpoint, seen as a rate-limit reset source.
///
/// The provider shares one instance with every subagent clone it spawns, so the
/// cache and the shared lookup slot keep parallel waiters from querying the
/// endpoint at the same time.
#[derive(Clone)]
struct UsageRateLimitSource {
    usage: SessionUsage,
}

impl UsageRateLimitSource {
    /// Moment at which the blocking reset of the usage snapshot lifts.
    async fn blocking_reset(&self) -> Option<SystemTime> {
        self.usage
            .lookup(CacheUse::Retry, false)
            .await
            .and_then(|snapshot| snapshot.blocking_reset_at(Utc::now()))
            .and_then(system_time_from_reset)
    }

    /// Wait that the session token usage limit requires, if the usage of the
    /// usage window reached the limit.
    ///
    /// Every failure to read a usage percentage, a limit that the usage is
    /// below, and a reset that is not in the future let the request go through.
    /// A failed lookup is cached for the same time as a successful one, so the
    /// usage endpoint is not queried for every request while it fails.
    async fn limit_wait(&self, fresh: bool) -> Option<UsageLimitWait> {
        let limit_percent = self.usage.limit.get()?;

        let Some(snapshot) = self.usage.lookup(CacheUse::Usage, fresh).await else {
            tracing::warn!(
                limit_percent,
                "token limit check skipped: no subscription usage data"
            );
            return None;
        };

        let Some(window) = self.usage.token_manager.usage_window(&snapshot) else {
            tracing::warn!(
                limit_percent,
                "token limit check skipped: the usage data has no usage window"
            );
            return None;
        };

        // The limit can change while the lookup runs. The decision uses the
        // limit that is current when the usage data arrives.
        let limit_percent = self.usage.limit.get()?;

        let usage_percent = rounded_percent(window.utilization);
        if usage_percent < limit_percent {
            return None;
        }

        let now = Utc::now();
        let Some(reset_at) = window.reset_at.filter(|reset_at| *reset_at > now) else {
            tracing::warn!(
                limit_percent,
                usage_percent,
                "token limit check skipped: the usage window has no future reset"
            );
            return None;
        };

        Some(UsageLimitWait {
            limit_percent,
            usage_percent,
            reset_at: system_time_from_reset(reset_at)?,
        })
    }
}

impl RateLimitResetSource for UsageRateLimitSource {
    fn reset_at(&self) -> Pin<Box<dyn Future<Output = Option<SystemTime>> + Send>> {
        let source = self.clone();
        Box::pin(async move { source.blocking_reset().await })
    }

    fn usage_limit_wait(
        &self,
        fresh: bool,
    ) -> Pin<Box<dyn Future<Output = Option<UsageLimitWait>> + Send>> {
        let source = self.clone();
        Box::pin(async move { source.limit_wait(fresh).await })
    }

    fn limit_changed(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let mut receiver = self.usage.limit.subscribe();
        Box::pin(async move {
            // The source holds a limit handle, so the channel stays open. A
            // closed channel must not wake the waiter.
            match receiver.changed().await {
                Ok(()) => {}
                Err(_) => std::future::pending().await,
            }
        })
    }
}

/// Convert a snapshot reset time into the `SystemTime` the retry loop expects.
fn system_time_from_reset(reset_at: DateTime<Utc>) -> Option<SystemTime> {
    // Sub-second precision is irrelevant for a wait measured in seconds, and a
    // reset before the Unix epoch is not representable.
    let secs = u64::try_from(reset_at.timestamp()).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}
