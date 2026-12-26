use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use llm_rs::llm::RateLimitResetSource;
use parking_lot::Mutex;

use crate::{OAuthTokenManager, RateLimitSnapshot, RateLimitWindow, TokenLimit};

use super::{CacheUse, CachedSnapshot, SessionUsage};

/// What the fake usage endpoint answers.
enum FakeAnswer {
    /// The endpoint reports this snapshot, or no usage data for `None`.
    Snapshot(Option<RateLimitSnapshot>),
    /// The endpoint fails with this error.
    Error(String),
    /// The endpoint never answers.
    Stall,
}

/// Token manager whose usage endpoint answers from a script and counts calls.
struct FakeTokenManager {
    client: reqwest::Client,
    answer: Mutex<FakeAnswer>,
    /// Time the endpoint takes to answer each lookup.
    delay: Mutex<Duration>,
    window: &'static str,
    lookups: AtomicUsize,
}

impl FakeTokenManager {
    /// A manager that reports the window `5h`.
    fn new(answer: FakeAnswer) -> Arc<Self> {
        Self::showing("5h", answer)
    }

    /// A manager that reports `window` as the usage window.
    fn showing(window: &'static str, answer: FakeAnswer) -> Arc<Self> {
        Arc::new(Self {
            client: reqwest::Client::new(),
            answer: Mutex::new(answer),
            delay: Mutex::new(Duration::ZERO),
            window,
            lookups: AtomicUsize::new(0),
        })
    }

    fn set_answer(&self, answer: FakeAnswer) {
        *self.answer.lock() = answer;
    }

    /// Make the endpoint wait `delay` before each answer.
    fn set_delay(&self, delay: Duration) {
        *self.delay.lock() = delay;
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

impl llm_rs::llm::TokenProvider for FakeTokenManager {
    fn get_access_token(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>> {
        Box::pin(async { Ok("access-token".to_string()) })
    }
}

#[async_trait::async_trait]
impl OAuthTokenManager for FakeTokenManager {
    fn client(&self) -> &reqwest::Client {
        &self.client
    }

    async fn fetch_rate_limit_snapshot(&self) -> Result<Option<RateLimitSnapshot>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let delay = *self.delay.lock();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let reply = match &*self.answer.lock() {
            FakeAnswer::Snapshot(snapshot) => Some(Ok(snapshot.clone())),
            FakeAnswer::Error(error) => Some(Err(error.clone())),
            FakeAnswer::Stall => None,
        };
        match reply {
            Some(Ok(snapshot)) => Ok(snapshot),
            Some(Err(error)) => Err(anyhow::anyhow!(error)),
            None => std::future::pending().await,
        }
    }

    fn format_usage(&self, snapshot: &RateLimitSnapshot) -> String {
        match snapshot.window(self.window) {
            Some(window) => format!("{}% used", crate::rounded_percent(window.utilization)),
            None => "no usage data".to_string(),
        }
    }

    fn usage_window<'a>(&self, snapshot: &'a RateLimitSnapshot) -> Option<&'a RateLimitWindow> {
        snapshot.window(self.window)
    }
}

/// A usage window named `name` that is `utilization` percent consumed.
fn window(name: &str, utilization: f64, reset_at: Option<DateTime<Utc>>) -> RateLimitWindow {
    RateLimitWindow {
        name: name.to_string(),
        utilization,
        reset_at,
    }
}

/// A snapshot of `windows`, out of quota when one of them is full.
fn snapshot(windows: Vec<RateLimitWindow>) -> RateLimitSnapshot {
    RateLimitSnapshot {
        limit_reached: windows
            .iter()
            .any(|window| window.utilization >= crate::EXHAUSTED_UTILIZATION),
        windows,
    }
}

/// A snapshot whose only window is exhausted and resets at `reset_at`.
fn exhausted_snapshot(reset_at: DateTime<Utc>) -> RateLimitSnapshot {
    snapshot(vec![window("5h", 100.0, Some(reset_at))])
}

/// A reset time one hour ahead, so that it stays in the future during the test.
fn one_hour_ahead() -> DateTime<Utc> {
    Utc::now() + ChronoDuration::hours(1)
}

/// A usage cache over a fake usage endpoint.
fn session_usage(manager: &Arc<FakeTokenManager>) -> SessionUsage {
    SessionUsage::new(Arc::clone(manager) as Arc<dyn OAuthTokenManager>)
}

/// Source and limit handle of a fake usage endpoint.
fn source_with_limit(
    manager: &Arc<FakeTokenManager>,
) -> (Arc<dyn RateLimitResetSource>, TokenLimit) {
    session_usage(manager).rate_limit_source_with_limit()
}

/// Rate-limit reset source of a fake usage endpoint, with no limit set.
fn reset_source(manager: &Arc<FakeTokenManager>) -> Arc<dyn RateLimitResetSource> {
    source_with_limit(manager).0
}

/// Unix epoch seconds of `reset_at` as the source reports it.
fn epoch_secs(reset_at: DateTime<Utc>) -> Result<u64> {
    Ok(u64::try_from(reset_at.timestamp())?)
}

#[tokio::test]
async fn waiters_share_one_usage_lookup() -> Result<()> {
    let reset_at = one_hour_ahead();
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(exhausted_snapshot(reset_at))));
    let source = reset_source(&manager);

    let first = source.reset_at().await;
    let second = source.reset_at().await;

    assert_eq!(first, second);
    assert_eq!(
        first,
        Some(UNIX_EPOCH + Duration::from_secs(epoch_secs(reset_at)?)),
        "the reset of the exhausted window reaches the retry loop"
    );
    assert_eq!(
        manager.lookups(),
        1,
        "a second waiter reuses the cached answer"
    );
    Ok(())
}

#[tokio::test]
async fn a_failed_lookup_reports_no_reset_and_is_cached() -> Result<()> {
    let manager =
        FakeTokenManager::new(FakeAnswer::Error("usage endpoint unavailable".to_string()));
    let source = reset_source(&manager);

    assert_eq!(source.reset_at().await, None);
    assert_eq!(source.reset_at().await, None);
    assert_eq!(
        manager.lookups(),
        1,
        "a negative answer is reused for the shorter time to live"
    );
    Ok(())
}

#[tokio::test]
async fn a_snapshot_without_a_blocking_reset_reports_no_reset() -> Result<()> {
    let stale_reset = Utc::now() - ChronoDuration::minutes(1);
    let manager =
        FakeTokenManager::new(FakeAnswer::Snapshot(Some(exhausted_snapshot(stale_reset))));
    let source = reset_source(&manager);

    assert_eq!(
        source.reset_at().await,
        None,
        "a reset that already passed cannot be waited for"
    );
    Ok(())
}

#[test]
fn a_snapshot_without_a_blocking_reset_is_cached_for_a_shorter_time() {
    let now = Instant::now();
    for usage in [Some(snapshot(vec![window("5h", 10.0, None)])), None] {
        let cached = CachedSnapshot {
            snapshot: usage,
            looked_up_at: now,
        };
        assert!(cached.is_fresh(CacheUse::Retry, now + Duration::from_secs(4)));
        assert!(!cached.is_fresh(CacheUse::Retry, now + Duration::from_secs(5)));
    }

    let blocking = CachedSnapshot {
        snapshot: Some(exhausted_snapshot(one_hour_ahead())),
        looked_up_at: now,
    };
    assert!(blocking.is_fresh(CacheUse::Retry, now + Duration::from_secs(29)));
    assert!(!blocking.is_fresh(CacheUse::Retry, now + Duration::from_secs(30)));
}

#[test]
fn the_usage_cache_is_fresh_for_five_minutes() {
    let now = Instant::now();
    for usage in [
        Some(snapshot(vec![window("5h", 10.0, None)])),
        Some(exhausted_snapshot(one_hour_ahead())),
        None,
    ] {
        let cached = CachedSnapshot {
            snapshot: usage,
            looked_up_at: now,
        };
        assert!(cached.is_fresh(CacheUse::Usage, now + Duration::from_secs(299)));
        assert!(!cached.is_fresh(CacheUse::Usage, now + Duration::from_secs(300)));
    }
}

#[tokio::test]
async fn no_limit_skips_the_usage_lookup() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(exhausted_snapshot(
        one_hour_ahead(),
    ))));
    let (source, limit) = source_with_limit(&manager);

    assert_eq!(limit.get(), None);
    assert_eq!(source.usage_limit_wait(false).await, None);
    assert_eq!(manager.lookups(), 0, "an unset limit needs no usage check");
    Ok(())
}

#[tokio::test]
async fn usage_below_the_limit_does_not_wait() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        79.4,
        Some(one_hour_ahead()),
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    assert_eq!(manager.lookups(), 1);
    Ok(())
}

#[tokio::test]
async fn usage_that_rounds_up_to_the_limit_waits() -> Result<()> {
    let reset_at = one_hour_ahead();
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        79.6,
        Some(reset_at),
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    let Some(wait) = source.usage_limit_wait(false).await else {
        anyhow::bail!("expected a wait at the limit");
    };
    assert_eq!(wait.limit_percent, 80);
    assert_eq!(wait.usage_percent, 80, "79.6 percent shows as 80 percent");
    assert_eq!(
        wait.reset_at,
        UNIX_EPOCH + Duration::from_secs(epoch_secs(reset_at)?)
    );
    Ok(())
}

#[tokio::test]
async fn usage_above_the_limit_waits() -> Result<()> {
    let reset_at = one_hour_ahead();
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.2,
        Some(reset_at),
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    let Some(wait) = source.usage_limit_wait(false).await else {
        anyhow::bail!("expected a wait above the limit");
    };
    assert_eq!(wait.limit_percent, 80);
    assert_eq!(wait.usage_percent, 85);
    Ok(())
}

#[tokio::test]
async fn a_limit_raised_during_the_lookup_lets_the_request_go() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.0,
        Some(one_hour_ahead()),
    )]))));
    manager.set_delay(Duration::from_millis(50));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    let raise = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        limit.set(Some(90));
    };
    let (wait, ()) = tokio::join!(source.usage_limit_wait(false), raise);
    assert_eq!(
        wait, None,
        "the new limit of 90 allows the usage of 85 percent"
    );
    Ok(())
}

#[tokio::test]
async fn a_limit_lowered_during_the_lookup_reports_the_new_limit() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        95.0,
        Some(one_hour_ahead()),
    )]))));
    manager.set_delay(Duration::from_millis(50));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    let lower = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        limit.set(Some(90));
    };
    let (wait, ()) = tokio::join!(source.usage_limit_wait(false), lower);
    let Some(wait) = wait else {
        anyhow::bail!("the new limit of 90 still blocks the usage of 95 percent");
    };
    assert_eq!(wait.limit_percent, 90);
    assert_eq!(wait.usage_percent, 95);
    Ok(())
}

#[tokio::test]
async fn the_usage_window_decides_the_wait() -> Result<()> {
    let usage = snapshot(vec![
        window("5h", 10.0, Some(one_hour_ahead())),
        window("primary", 90.0, Some(one_hour_ahead())),
    ]);

    let manager = FakeTokenManager::showing("primary", FakeAnswer::Snapshot(Some(usage.clone())));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));
    let Some(wait) = source.usage_limit_wait(false).await else {
        anyhow::bail!("the primary window decides for OpenAI");
    };
    assert_eq!(wait.usage_percent, 90);

    let manager = FakeTokenManager::showing("5h", FakeAnswer::Snapshot(Some(usage)));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));
    assert_eq!(
        source.usage_limit_wait(false).await,
        None,
        "the 5h window decides for Claude"
    );
    Ok(())
}

#[tokio::test]
async fn a_snapshot_without_the_usage_window_fails_open() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "7d",
        90.0,
        Some(one_hour_ahead()),
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    Ok(())
}

#[tokio::test]
async fn no_usage_data_fails_open() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(None));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    Ok(())
}

#[tokio::test]
async fn a_lookup_error_fails_open() -> Result<()> {
    let manager =
        FakeTokenManager::new(FakeAnswer::Error("usage endpoint unavailable".to_string()));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_lookup_timeout_fails_open() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Stall);
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    Ok(())
}

#[tokio::test]
async fn a_reset_that_already_passed_fails_open() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.0,
        Some(Utc::now() - ChronoDuration::minutes(1)),
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    Ok(())
}

#[tokio::test]
async fn a_window_without_a_reset_time_fails_open() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h", 85.0, None,
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert_eq!(source.usage_limit_wait(false).await, None);
    Ok(())
}

#[tokio::test]
async fn a_fresh_lookup_bypasses_and_replaces_the_cache() -> Result<()> {
    let reset_at = one_hour_ahead();
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.0,
        Some(reset_at),
    )]))));
    let (source, limit) = source_with_limit(&manager);
    limit.set(Some(80));

    assert!(source.usage_limit_wait(false).await.is_some());
    manager.set_answer(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        10.0,
        Some(reset_at),
    )]))));

    assert!(
        source.usage_limit_wait(false).await.is_some(),
        "the cached usage is reused"
    );
    assert_eq!(manager.lookups(), 1);

    assert_eq!(
        source.usage_limit_wait(true).await,
        None,
        "a fresh check reads the new usage"
    );
    assert_eq!(manager.lookups(), 2);

    assert_eq!(
        source.usage_limit_wait(false).await,
        None,
        "the fresh lookup replaced the cache"
    );
    assert_eq!(manager.lookups(), 2);
    Ok(())
}

#[tokio::test]
async fn the_display_text_and_the_limit_check_share_one_lookup() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.0,
        Some(one_hour_ahead()),
    )]))));
    let usage = session_usage(&manager);
    let (source, limit) = usage.rate_limit_source_with_limit();
    limit.set(Some(80));

    assert_eq!(usage.formatted_usage().await.as_deref(), Some("85% used"));
    assert!(
        source.usage_limit_wait(false).await.is_some(),
        "the usage reached the limit"
    );
    assert_eq!(
        manager.lookups(),
        1,
        "the limit check after the poll reuses the lookup of the poll"
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_polls_share_one_usage_lookup() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.0,
        Some(one_hour_ahead()),
    )]))));
    manager.set_delay(Duration::from_millis(50));
    let first = session_usage(&manager);
    let second = first.clone();

    let (first_text, second_text) = tokio::join!(first.formatted_usage(), second.formatted_usage());

    assert_eq!(first_text.as_deref(), Some("85% used"));
    assert_eq!(second_text, first_text, "both callers see the same usage");
    assert_eq!(
        manager.lookups(),
        1,
        "a lookup in flight is shared by both callers"
    );
    Ok(())
}

#[tokio::test]
async fn clones_of_the_usage_handle_share_the_cache_and_the_limit() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h",
        85.0,
        Some(one_hour_ahead()),
    )]))));
    let usage = session_usage(&manager);
    let clone = usage.clone();

    assert_eq!(usage.formatted_usage().await, clone.formatted_usage().await);
    assert_eq!(
        manager.lookups(),
        2,
        "each poll of a clone queries the endpoint"
    );

    let (source, limit) = usage.rate_limit_source_with_limit();
    assert_eq!(
        source.usage_limit_wait(false).await,
        None,
        "an unset limit needs no wait"
    );
    limit.set(Some(80));
    assert!(
        source.usage_limit_wait(false).await.is_some(),
        "the source reads the limit handle of the caller"
    );
    assert_eq!(
        manager.lookups(),
        2,
        "the limit check reuses the lookup of the last poll"
    );
    Ok(())
}

#[tokio::test]
async fn the_retry_path_refetches_after_five_seconds_without_a_blocking_reset() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(Some(snapshot(vec![window(
        "5h", 10.0, None,
    )]))));
    let usage = session_usage(&manager);
    let source = usage.rate_limit_source_with_limit().0;

    assert_eq!(source.reset_at().await, None);
    assert_eq!(manager.lookups(), 1);

    // Age the cached entry past the retry time to live.
    {
        let mut cached = usage.cached.lock();
        let entry = cached
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("expected a cached entry"))?;
        entry.looked_up_at = Instant::now() - Duration::from_secs(5);
    }

    assert_eq!(source.reset_at().await, None);
    assert_eq!(
        manager.lookups(),
        2,
        "a retry lookup without a blocking reset refreshes after 5 s"
    );
    Ok(())
}

#[test]
fn a_cloned_limit_handle_shares_the_value() {
    let limit = TokenLimit::default();
    let clone = limit.clone();

    clone.set(Some(80));
    assert_eq!(limit.get(), Some(80));

    limit.set(None);
    assert_eq!(clone.get(), None);

    limit.set(Some(0));
    assert_eq!(limit.get(), None, "zero clears the limit");
}

#[test]
fn a_limit_above_one_hundred_is_ignored() {
    let limit = TokenLimit::default();
    limit.set(Some(80));

    limit.set(Some(101));
    assert_eq!(limit.get(), Some(80), "a value above 100 changes nothing");
}

#[tokio::test(start_paused = true)]
async fn a_limit_change_resolves_the_limit_changed_future() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(None));
    let (source, limit) = source_with_limit(&manager);

    let changed = source.limit_changed();
    limit.set(Some(80));
    tokio::time::timeout(Duration::from_secs(1), changed)
        .await
        .map_err(|_| anyhow::anyhow!("a new limit must resolve the limit_changed future"))?;

    let cleared = source.limit_changed();
    limit.set(None);
    tokio::time::timeout(Duration::from_secs(1), cleared)
        .await
        .map_err(|_| anyhow::anyhow!("clearing the limit must resolve the limit_changed future"))?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn setting_the_stored_limit_again_wakes_no_waiter() -> Result<()> {
    let manager = FakeTokenManager::new(FakeAnswer::Snapshot(None));
    let (source, limit) = source_with_limit(&manager);

    limit.set(Some(80));
    limit.set(Some(80));
    let changed = source.limit_changed();
    let outcome = tokio::time::timeout(Duration::from_secs(1), changed).await;

    assert!(
        outcome.is_err(),
        "setting the stored limit again must not resolve the limit_changed future"
    );
    Ok(())
}
