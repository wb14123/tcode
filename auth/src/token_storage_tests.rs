use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};

use crate::{
    BaseTokenManager, OAuthProvider, OAuthTokens, TokenRefresher, claude,
    oauth_token_storage_path_in, openai,
};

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

fn read_tokens(path: &Path) -> Result<OAuthTokens> {
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

fn dir_entries(dir: &Path) -> Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        names.push(entry?.file_name());
    }
    names.sort();
    Ok(names)
}

#[derive(Debug, Clone, Copy)]
struct StaticRefresher;

#[async_trait::async_trait]
impl TokenRefresher for StaticRefresher {
    async fn refresh(&self, _client: &reqwest::Client, refresh_token: &str) -> Result<OAuthTokens> {
        Ok(token_fixture(
            &format!("refreshed-{refresh_token}"),
            &format!("{refresh_token}-next"),
            now_secs() + 3_600,
        ))
    }
}

#[test]
fn claude_default_path_is_unsuffixed() {
    let home_dir = Path::new("/fake-home");

    assert_eq!(
        oauth_token_storage_path_in(home_dir, OAuthProvider::Claude, None),
        PathBuf::from("/fake-home/.tcode/auth/claude_tokens.json")
    );
    assert_eq!(
        claude::TokenManager::storage_path_in(home_dir, None),
        PathBuf::from("/fake-home/.tcode/auth/claude_tokens.json")
    );
}

#[test]
fn claude_profile_path_is_suffixed() {
    let home_dir = Path::new("/fake-home");

    assert_eq!(
        oauth_token_storage_path_in(home_dir, OAuthProvider::Claude, Some("work")),
        PathBuf::from("/fake-home/.tcode/auth/claude_tokens-work.json")
    );
    assert_eq!(
        claude::TokenManager::storage_path_in(home_dir, Some("work")),
        PathBuf::from("/fake-home/.tcode/auth/claude_tokens-work.json")
    );
}

#[test]
fn openai_default_path_is_unsuffixed() {
    let home_dir = Path::new("/fake-home");

    assert_eq!(
        oauth_token_storage_path_in(home_dir, OAuthProvider::OpenAi, None),
        PathBuf::from("/fake-home/.tcode/auth/openai_tokens.json")
    );
    assert_eq!(
        openai::TokenManager::storage_path_in(home_dir, None),
        PathBuf::from("/fake-home/.tcode/auth/openai_tokens.json")
    );
}

#[test]
fn openai_profile_path_is_suffixed() {
    let home_dir = Path::new("/fake-home");

    assert_eq!(
        oauth_token_storage_path_in(home_dir, OAuthProvider::OpenAi, Some("work")),
        PathBuf::from("/fake-home/.tcode/auth/openai_tokens-work.json")
    );
    assert_eq!(
        openai::TokenManager::storage_path_in(home_dir, Some("work")),
        PathBuf::from("/fake-home/.tcode/auth/openai_tokens-work.json")
    );
}

#[test]
fn claude_profile_load_does_not_fall_back_to_default_file() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let home_dir = dir.path();
    let default_path = claude::TokenManager::storage_path_in(home_dir, None);

    write_tokens(
        &default_path,
        &token_fixture("default-token", "refresh-token", now_secs() + 3_600),
    )?;

    assert!(claude::TokenManager::load_in(home_dir, Some("work")).is_none());
    assert!(claude::TokenManager::load_in(home_dir, None).is_some());
    Ok(())
}

#[test]
fn openai_profile_load_does_not_fall_back_to_default_file() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let home_dir = dir.path();
    let default_path = openai::TokenManager::storage_path_in(home_dir, None);

    write_tokens(
        &default_path,
        &token_fixture("default-token", "refresh-token", now_secs() + 3_600),
    )?;

    assert!(openai::TokenManager::load_in(home_dir, Some("work")).is_none());
    assert!(openai::TokenManager::load_in(home_dir, None).is_some());
    Ok(())
}

#[tokio::test]
async fn refresh_from_default_path_saves_back_to_default_path() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let home_dir = dir.path();
    let default_path = claude::TokenManager::storage_path_in(home_dir, None);
    let profile_path = claude::TokenManager::storage_path_in(home_dir, Some("work"));

    write_tokens(
        &default_path,
        &token_fixture("old-default", "default-refresh", 0),
    )?;
    write_tokens(
        &profile_path,
        &token_fixture("work-token", "work-refresh", now_secs() + 3_600),
    )?;

    let manager = BaseTokenManager::load_from_file(&default_path, StaticRefresher)
        .expect("default token file should load");

    assert_eq!(
        manager.get_access_token().await?,
        "refreshed-default-refresh"
    );
    assert_eq!(
        read_tokens(&default_path)?.access_token,
        "refreshed-default-refresh"
    );
    assert_eq!(read_tokens(&profile_path)?.access_token, "work-token");
    Ok(())
}

#[tokio::test]
async fn refresh_from_profile_path_saves_back_to_profile_path() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let home_dir = dir.path();
    let default_path = openai::TokenManager::storage_path_in(home_dir, None);
    let profile_path = openai::TokenManager::storage_path_in(home_dir, Some("work"));

    write_tokens(
        &default_path,
        &token_fixture("default-token", "default-refresh", now_secs() + 3_600),
    )?;
    write_tokens(&profile_path, &token_fixture("old-work", "work-refresh", 0))?;

    let manager = BaseTokenManager::load_from_file(&profile_path, StaticRefresher)
        .expect("profile token file should load");

    assert_eq!(manager.get_access_token().await?, "refreshed-work-refresh");
    assert_eq!(
        read_tokens(&profile_path)?.access_token,
        "refreshed-work-refresh"
    );
    assert_eq!(read_tokens(&default_path)?.access_token, "default-token");
    Ok(())
}

#[tokio::test]
async fn save_tokens_replaces_old_content_and_keeps_mode_0600() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = TestDir::new("auth-token-storage");
    let path = dir.path().join("tokens.json");
    std::fs::write(&path, b"old-content")?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;

    let tokens = token_fixture("saved-access", "saved-refresh", 1_700_000_000);
    let manager = BaseTokenManager::new(tokens.clone(), path.clone(), StaticRefresher);
    manager.save_tokens().await?;

    assert_eq!(read_tokens(&path)?, tokens);
    let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    Ok(())
}

#[tokio::test]
async fn save_tokens_leaves_no_temporary_files() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let path = dir.path().join("tokens.json");
    let manager = BaseTokenManager::new(
        token_fixture("saved-access", "saved-refresh", 1_700_000_000),
        path,
        StaticRefresher,
    );
    manager.save_tokens().await?;

    assert_eq!(
        dir_entries(dir.path())?,
        vec![OsString::from("tokens.json")]
    );
    Ok(())
}

#[tokio::test]
async fn save_tokens_failed_rename_removes_temporary_file() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let target = dir.path().join("tokens.json");
    // A non-empty directory at the target path makes the rename fail.
    std::fs::create_dir_all(&target)?;
    std::fs::write(target.join("keep.txt"), b"keep")?;

    let manager = BaseTokenManager::new(
        token_fixture("saved-access", "saved-refresh", 1_700_000_000),
        target.clone(),
        StaticRefresher,
    );
    let result = manager.save_tokens().await;

    let error = result.expect_err("save must fail when the target is a directory");
    let message = error.to_string();
    assert!(message.contains("tokens.json"), "{message}");
    assert!(target.is_dir());
    assert_eq!(std::fs::read(target.join("keep.txt"))?, b"keep");
    assert_eq!(
        dir_entries(dir.path())?,
        vec![OsString::from("tokens.json")]
    );
    Ok(())
}

#[tokio::test]
async fn save_tokens_reader_sees_only_complete_json() -> Result<()> {
    let dir = TestDir::new("auth-token-storage");
    let path = dir.path().join("tokens.json");
    let manager = BaseTokenManager::new(
        token_fixture("token-0", "refresh-0", 1_700_000_000),
        path.clone(),
        StaticRefresher,
    );
    manager.save_tokens().await?;

    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader_path = path.clone();
    let reader = std::thread::spawn(move || -> Result<usize> {
        let mut reads = 0usize;
        while !reader_stop.load(Ordering::Relaxed) {
            let content = std::fs::read(&reader_path)?;
            if content.is_empty() {
                anyhow::bail!("reader saw an empty token file");
            }
            let tokens: OAuthTokens = serde_json::from_slice(&content)
                .with_context(|| format!("reader saw invalid JSON of {} bytes", content.len()))?;
            if !tokens.access_token.starts_with("token-") {
                anyhow::bail!("reader saw unexpected token content");
            }
            reads += 1;
            std::thread::yield_now();
        }
        Ok(reads)
    });

    for i in 1..=50 {
        let tokens = token_fixture(
            &format!("token-{i}"),
            &format!("refresh-{i}"),
            1_700_000_000 + i,
        );
        *manager.tokens().write().await = tokens;
        manager.save_tokens().await?;
    }
    stop.store(true, Ordering::Relaxed);
    let reads = reader
        .join()
        .map_err(|_| anyhow::anyhow!("reader thread panicked"))??;
    assert!(reads > 0, "reader must have read at least one token file");
    Ok(())
}
