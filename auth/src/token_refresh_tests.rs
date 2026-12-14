use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use parking_lot::Mutex;
use tracing::field::Visit;
use tracing::{Event, Metadata, Subscriber};

use crate::{BaseTokenManager, OAuthTokens, TokenRefresher};

/// Per-test temp dir under the workspace target dir; removed on drop
/// (cleanup runs on success and on panic).
struct TestDir(PathBuf);

impl TestDir {
    fn new(module: &str) -> Self {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/test-tmp/{module}"));
        std::fs::create_dir_all(&root).expect("failed to create test root");
        let dir = root.join(uuid::Uuid::new_v4().to_string());
        // Cleanup before: remove any stale leftover at this exact path.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("failed to create test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock should be after unix epoch")
        .as_secs()
}

fn token_fixture(access_token: &str, refresh_token: &str, expires_at: u64) -> OAuthTokens {
    OAuthTokens {
        access_token: access_token.to_string(),
        refresh_token: refresh_token.to_string(),
        expires_at,
        account_id: None,
    }
}

fn write_tokens(path: &Path, tokens: &OAuthTokens) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(tokens)?)?;
    Ok(())
}

fn write_tokens_compact(path: &Path, tokens: &OAuthTokens) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(tokens)?;
    std::fs::write(path, &bytes)?;
    Ok(bytes)
}

fn read_tokens(path: &Path) -> Result<OAuthTokens> {
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

type RefreshAction = Arc<dyn Fn(&str) -> Result<OAuthTokens> + Send + Sync>;

#[derive(Clone)]
struct TestRefresher {
    calls: Arc<Mutex<Vec<String>>>,
    action: RefreshAction,
}

impl TestRefresher {
    fn new(
        action: impl Fn(&str) -> Result<OAuthTokens> + Send + Sync + 'static,
    ) -> (Self, Arc<Mutex<Vec<String>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: Arc::clone(&calls),
                action: Arc::new(action),
            },
            calls,
        )
    }

    fn returning(tokens: OAuthTokens) -> (Self, Arc<Mutex<Vec<String>>>) {
        Self::new(move |_| Ok(tokens.clone()))
    }

    fn failing(message: &'static str) -> (Self, Arc<Mutex<Vec<String>>>) {
        Self::new(move |_| Err(anyhow::anyhow!(message)))
    }
}

#[async_trait::async_trait]
impl TokenRefresher for TestRefresher {
    async fn refresh(&self, _client: &reqwest::Client, refresh_token: &str) -> Result<OAuthTokens> {
        self.calls.lock().push(refresh_token.to_string());
        (self.action)(refresh_token)
    }
}

/// Minimal tracing subscriber that records all event messages for log checks.
#[derive(Default)]
struct LogCapture {
    messages: Mutex<Vec<String>>,
}

impl LogCapture {
    fn messages(&self) -> Vec<String> {
        self.messages.lock().clone()
    }
}

impl Subscriber for LogCapture {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut visitor = MessageVisitor(Vec::new());
        event.record(&mut visitor);
        self.messages.lock().push(visitor.0.join(" "));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

struct MessageVisitor(Vec<String>);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={:?}", field.name(), value));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push(format!("{}={}", field.name(), value));
    }
}

#[tokio::test]
async fn expired_memory_adopts_usable_disk_token_without_refresh_or_save() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expires_at = now_secs() + 3_600;
    let memory = token_fixture("memory-old", "memory-refresh", 0);
    let disk = token_fixture("disk-fresh", "disk-refresh", expires_at);
    let raw_before = write_tokens_compact(&path, &disk)?;

    let (refresher, calls) =
        TestRefresher::returning(token_fixture("refreshed", "next-refresh", expires_at));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "disk-fresh");
    assert!(calls.lock().is_empty(), "no refresh call is expected");
    assert_eq!(manager.tokens().read().await.access_token, "disk-fresh");
    assert_eq!(
        std::fs::read(&path)?,
        raw_before,
        "the token file must not be rewritten"
    );
    Ok(())
}

#[tokio::test]
async fn valid_memory_token_ignores_different_disk_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expires_at = now_secs() + 3_600;
    let memory = token_fixture("memory-current", "memory-refresh", expires_at);
    let disk = token_fixture("disk-other", "disk-refresh", expires_at);
    write_tokens(&path, &disk)?;

    let (refresher, calls) =
        TestRefresher::returning(token_fixture("refreshed", "next-refresh", expires_at));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "memory-current");
    assert!(calls.lock().is_empty(), "no refresh call is expected");
    assert_eq!(manager.tokens().read().await.access_token, "memory-current");
    assert_eq!(read_tokens(&path)?.access_token, "disk-other");
    Ok(())
}

#[tokio::test]
async fn expired_memory_refreshes_with_disk_refresh_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let memory = token_fixture("memory-old", "memory-refresh", 0);
    let mut disk = token_fixture("disk-old", "disk-refresh", 0);
    disk.account_id = Some("account-1".to_string());
    write_tokens(&path, &disk)?;

    let expires_at = now_secs() + 3_600;
    let (refresher, calls) =
        TestRefresher::returning(token_fixture("new-access", "new-refresh", expires_at));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "new-access");
    assert_eq!(calls.lock().as_slice(), ["disk-refresh".to_string()]);
    let saved = read_tokens(&path)?;
    assert_eq!(saved.access_token, "new-access");
    assert_eq!(saved.refresh_token, "new-refresh");
    assert_eq!(saved.account_id.as_deref(), Some("account-1"));
    Ok(())
}

#[tokio::test]
async fn failed_refresh_adopts_disk_token_saved_by_another_process() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    write_tokens(&path, &token_fixture("disk-old", "disk-refresh", 0))?;
    let memory = token_fixture("memory-old", "memory-refresh", 0);

    let other_expires_at = now_secs() + 3_600;
    let other_path = path.clone();
    let (refresher, calls) = TestRefresher::new(move |_| -> Result<OAuthTokens> {
        write_tokens(
            &other_path,
            &token_fixture("other-process-token", "other-refresh", other_expires_at),
        )?;
        anyhow::bail!("refresh HTTP 401: refresh token reused")
    });
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "other-process-token");
    assert_eq!(calls.lock().len(), 1);
    assert_eq!(
        manager.tokens().read().await.access_token,
        "other-process-token"
    );
    Ok(())
}

#[tokio::test]
async fn failed_refresh_with_expired_disk_token_returns_detailed_error() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expired_at = now_secs().saturating_sub(60);
    let disk = token_fixture("disk-old", "disk-refresh", expired_at);
    let raw_before = write_tokens_compact(&path, &disk)?;
    let memory = token_fixture("memory-old", "memory-refresh", 0);

    let (refresher, calls) = TestRefresher::failing("refresh HTTP 400: invalid_grant");
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    let message = manager
        .get_access_token()
        .await
        .expect_err("refresh must fail")
        .to_string();

    assert_eq!(calls.lock().len(), 1);
    assert!(message.contains("expired token renewal"), "{message}");
    assert!(
        message.contains("refresh HTTP 400: invalid_grant"),
        "{message}"
    );
    assert!(
        message.contains(path.to_str().expect("test path is UTF-8")),
        "{message}"
    );
    assert!(
        message.contains(&format!("expires_at {expired_at}")),
        "{message}"
    );
    assert!(message.contains("token expired"), "{message}");
    assert!(
        message.contains("No second refresh was attempted"),
        "{message}"
    );
    assert!(message.contains("Another process"), "{message}");
    assert_eq!(
        manager.tokens().read().await.access_token,
        "disk-old",
        "the newest base token must stay in memory"
    );
    assert_eq!(
        std::fs::read(&path)?,
        raw_before,
        "a failed refresh must not save to disk"
    );
    Ok(())
}

#[tokio::test]
async fn failed_refresh_with_missing_token_file_reports_not_found() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let (refresher, calls) = TestRefresher::failing("refresh network error");
    let manager = BaseTokenManager::new(
        token_fixture("memory-old", "memory-refresh", 0),
        path.clone(),
        refresher,
    );

    let message = manager
        .get_access_token()
        .await
        .expect_err("refresh must fail")
        .to_string();

    assert_eq!(calls.lock().len(), 1);
    assert!(message.contains("file not found"), "{message}");
    assert!(
        message.contains(path.to_str().expect("test path is UTF-8")),
        "{message}"
    );
    assert!(message.contains("refresh network error"), "{message}");
    assert!(
        message.contains("No second refresh was attempted"),
        "{message}"
    );
    Ok(())
}

#[tokio::test]
async fn failed_refresh_with_unreadable_token_file_reports_read_error() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    // A directory at the token path makes read_to_string fail with a read error.
    std::fs::create_dir_all(&path)?;

    let (refresher, calls) = TestRefresher::failing("refresh HTTP 503: unavailable");
    let manager = BaseTokenManager::new(
        token_fixture("memory-old", "memory-refresh", 0),
        path.clone(),
        refresher,
    );

    let message = manager
        .get_access_token()
        .await
        .expect_err("refresh must fail")
        .to_string();

    assert_eq!(calls.lock().len(), 1);
    assert!(message.contains("read error:"), "{message}");
    assert!(
        message.contains(path.to_str().expect("test path is UTF-8")),
        "{message}"
    );
    assert!(
        message.contains("refresh HTTP 503: unavailable"),
        "{message}"
    );
    assert!(
        message.contains("No second refresh was attempted"),
        "{message}"
    );
    Ok(())
}

#[tokio::test]
async fn failed_refresh_with_invalid_token_file_reports_invalid_json() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    std::fs::write(&path, b"{ this is not json")?;

    let (refresher, calls) = TestRefresher::failing("refresh parse error");
    let manager = BaseTokenManager::new(
        token_fixture("memory-old", "memory-refresh", 0),
        path.clone(),
        refresher,
    );

    let message = manager
        .get_access_token()
        .await
        .expect_err("refresh must fail")
        .to_string();

    assert_eq!(calls.lock().len(), 1);
    assert!(message.contains("invalid JSON:"), "{message}");
    assert!(
        message.contains(path.to_str().expect("test path is UTF-8")),
        "{message}"
    );
    assert!(message.contains("refresh parse error"), "{message}");
    assert!(
        message.contains("No second refresh was attempted"),
        "{message}"
    );
    Ok(())
}

#[tokio::test]
async fn cooldown_reads_disk_and_skips_refresh_until_usable_token_exists() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expired_at = now_secs().saturating_sub(60);
    write_tokens(
        &path,
        &token_fixture("disk-old", "disk-refresh", expired_at),
    )?;
    let (refresher, calls) = TestRefresher::failing("refresh HTTP 500: upstream error");
    let manager = BaseTokenManager::new(
        token_fixture("memory-old", "memory-refresh", expired_at),
        path.clone(),
        refresher,
    );

    let first = manager
        .get_access_token()
        .await
        .expect_err("first refresh must fail")
        .to_string();
    assert_eq!(calls.lock().len(), 1);
    assert!(
        first.contains("refresh HTTP 500: upstream error"),
        "{first}"
    );

    // During the cooldown the file is read again, but no refresh is attempted.
    let second = manager
        .get_access_token()
        .await
        .expect_err("cooldown must return an error")
        .to_string();
    assert_eq!(calls.lock().len(), 1, "cooldown must block refreshes");
    assert!(
        second.contains("refresh HTTP 500: upstream error"),
        "{second}"
    );
    assert!(
        second.contains(&format!("expires_at {expired_at}")),
        "{second}"
    );
    assert!(
        second.contains("No second refresh was attempted"),
        "{second}"
    );

    // Another process writes a usable token during the cooldown.
    write_tokens(
        &path,
        &token_fixture("other-process-token", "other-refresh", now_secs() + 3_600),
    )?;
    assert_eq!(manager.get_access_token().await?, "other-process-token");
    assert_eq!(
        calls.lock().len(),
        1,
        "a usable disk token must not trigger a refresh"
    );
    Ok(())
}

#[tokio::test]
async fn refresh_attempt_is_allowed_after_cooldown_ends() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expired_at = now_secs().saturating_sub(60);
    write_tokens(
        &path,
        &token_fixture("disk-old", "disk-refresh", expired_at),
    )?;
    let (refresher, calls) = TestRefresher::failing("refresh HTTP 500: upstream error");
    let manager = BaseTokenManager::new(
        token_fixture("memory-old", "memory-refresh", expired_at),
        path.clone(),
        refresher,
    )
    .with_renewal_failure_cooldown(Duration::from_millis(50));

    assert!(manager.get_access_token().await.is_err());
    assert_eq!(calls.lock().len(), 1);

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(manager.get_access_token().await.is_err());
    assert_eq!(calls.lock().len(), 2);
    Ok(())
}

#[tokio::test]
async fn expiring_memory_with_same_disk_token_still_refreshes() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let memory = token_fixture("same-access", "same-refresh", now_secs() + 120);
    write_tokens(&path, &memory)?;
    let (refresher, calls) = TestRefresher::returning(token_fixture(
        "new-access",
        "new-refresh",
        now_secs() + 3_600,
    ));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "new-access");
    assert_eq!(calls.lock().as_slice(), ["same-refresh".to_string()]);
    assert_eq!(read_tokens(&path)?.access_token, "new-access");
    Ok(())
}

#[tokio::test]
async fn expiring_memory_adopts_different_usable_disk_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let memory = token_fixture("memory-old", "memory-refresh", now_secs() + 120);
    let disk = token_fixture("disk-fresh", "disk-refresh", now_secs() + 3_600);
    let raw_before = write_tokens_compact(&path, &disk)?;
    let (refresher, calls) = TestRefresher::returning(token_fixture(
        "refreshed",
        "next-refresh",
        now_secs() + 3_600,
    ));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "disk-fresh");
    assert!(calls.lock().is_empty(), "no refresh call is expected");
    assert_eq!(
        std::fs::read(&path)?,
        raw_before,
        "the token file must not be rewritten"
    );
    Ok(())
}

#[tokio::test]
async fn expired_disk_token_does_not_replace_usable_memory_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let memory = token_fixture("memory-old", "memory-refresh", now_secs() + 120);
    let disk = token_fixture("disk-old", "disk-refresh", now_secs().saturating_sub(60));
    write_tokens(&path, &disk)?;
    let (refresher, calls) = TestRefresher::returning(token_fixture(
        "new-access",
        "new-refresh",
        now_secs() + 3_600,
    ));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "new-access");
    assert_eq!(calls.lock().as_slice(), ["memory-refresh".to_string()]);
    Ok(())
}

#[tokio::test]
async fn older_expired_disk_token_does_not_replace_newer_expired_memory_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let memory = token_fixture(
        "memory-old",
        "memory-refresh",
        now_secs().saturating_sub(30),
    );
    let disk = token_fixture("disk-old", "disk-refresh", now_secs().saturating_sub(90));
    write_tokens(&path, &disk)?;
    let (refresher, calls) = TestRefresher::returning(token_fixture(
        "new-access",
        "new-refresh",
        now_secs() + 3_600,
    ));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(manager.get_access_token().await?, "new-access");
    assert_eq!(calls.lock().as_slice(), ["memory-refresh".to_string()]);
    Ok(())
}

#[tokio::test]
async fn rejected_renewal_adopts_usable_disk_token_with_different_access_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expires_at = now_secs() + 3_600;
    let memory = token_fixture("rejected-token", "memory-refresh", expires_at);
    let disk = token_fixture("disk-fresh", "disk-refresh", expires_at);
    let raw_before = write_tokens_compact(&path, &disk)?;

    let (refresher, calls) =
        TestRefresher::returning(token_fixture("refreshed", "next-refresh", expires_at));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(
        manager.renew_access_token("rejected-token").await?,
        "disk-fresh"
    );
    assert!(calls.lock().is_empty(), "no refresh call is expected");
    assert_eq!(manager.tokens().read().await.access_token, "disk-fresh");
    assert_eq!(std::fs::read(&path)?, raw_before);
    Ok(())
}

#[tokio::test]
async fn rejected_renewal_does_not_accept_same_rejected_disk_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expires_at = now_secs() + 3_600;
    let memory = token_fixture("rejected-token", "memory-refresh", expires_at);
    let disk = token_fixture("rejected-token", "disk-refresh", expires_at);
    write_tokens(&path, &disk)?;

    let (refresher, calls) =
        TestRefresher::returning(token_fixture("refreshed", "next-refresh", expires_at));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(
        manager.renew_access_token("rejected-token").await?,
        "refreshed"
    );
    assert_eq!(calls.lock().as_slice(), ["memory-refresh".to_string()]);
    Ok(())
}

#[tokio::test]
async fn rejected_renewal_error_notes_same_rejected_disk_token() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expires_at = now_secs() + 3_600;
    let memory = token_fixture("rejected-token", "memory-refresh", expires_at);
    let disk = token_fixture("rejected-token", "disk-refresh", expires_at);
    write_tokens(&path, &disk)?;

    let (refresher, calls) = TestRefresher::failing("refresh HTTP 401: token revoked");
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    let message = manager
        .renew_access_token("rejected-token")
        .await
        .expect_err("refresh must fail")
        .to_string();

    assert_eq!(calls.lock().len(), 1);
    assert!(message.contains("rejected token renewal"), "{message}");
    assert!(
        message.contains("same access token as the rejected token"),
        "{message}"
    );
    assert!(
        message.contains("refresh HTTP 401: token revoked"),
        "{message}"
    );
    assert!(
        message.contains("No second refresh was attempted"),
        "{message}"
    );
    assert_eq!(manager.tokens().read().await.access_token, "rejected-token");
    Ok(())
}

#[tokio::test]
async fn rejected_renewal_returns_current_memory_token_when_already_changed() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expires_at = now_secs() + 3_600;
    let memory = token_fixture("memory-fresh", "memory-refresh", expires_at);
    let disk = token_fixture("disk-other", "disk-refresh", expires_at);
    write_tokens(&path, &disk)?;

    let (refresher, calls) =
        TestRefresher::returning(token_fixture("refreshed", "next-refresh", expires_at));
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    assert_eq!(
        manager.renew_access_token("rejected-old-token").await?,
        "memory-fresh"
    );
    assert!(calls.lock().is_empty(), "no refresh call is expected");
    assert_eq!(manager.tokens().read().await.access_token, "memory-fresh");
    assert_eq!(read_tokens(&path)?.access_token, "disk-other");
    Ok(())
}

#[tokio::test]
async fn renewal_error_and_logs_omit_token_values() -> Result<()> {
    let dir = TestDir::new("auth-token-refresh");
    let path = dir.path().join("tokens.json");
    let expired_at = now_secs().saturating_sub(60);
    let disk = token_fixture("secret-disk-access", "secret-disk-refresh", expired_at);
    write_tokens(&path, &disk)?;
    let memory = token_fixture("secret-memory-access", "secret-memory-refresh", 0);

    let (refresher, _calls) = TestRefresher::failing("refresh HTTP 500: server error");
    let manager = BaseTokenManager::new(memory, path.clone(), refresher);

    let capture = Arc::new(LogCapture::default());
    let result = {
        let _guard = tracing::subscriber::set_default(Arc::clone(&capture));
        manager.get_access_token().await
    };
    let message = result.expect_err("refresh must fail").to_string();
    let logs = capture.messages();
    assert!(
        !logs.is_empty(),
        "the failure must be logged at warning level"
    );

    let secrets = [
        "secret-memory-access",
        "secret-memory-refresh",
        "secret-disk-access",
        "secret-disk-refresh",
    ];
    for secret in secrets {
        assert!(
            !message.contains(secret),
            "error leaked {secret}: {message}"
        );
        for log in &logs {
            assert!(!log.contains(secret), "log leaked {secret}: {log}");
        }
    }
    Ok(())
}
