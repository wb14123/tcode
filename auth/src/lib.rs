//! OAuth token management for LLM providers.
//!
//! Provides a shared generic [`BaseTokenManager`] that handles token persistence
//! (with 0600 permissions), expiry checking, and double-checked-locking refresh.
//! Provider-specific modules ([`claude`], [`openai`]) supply only the refresh
//! function via the [`TokenRefresher`] trait.

pub mod claude;
pub mod openai;

mod rate_limit_source;

#[cfg(test)]
mod rate_limit_tests;

#[cfg(test)]
mod token_refresh_tests;

#[cfg(test)]
mod token_storage_tests;

pub use rate_limit_source::SessionUsage;

use std::ffi::OsString;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use tokio::sync::{RwLock, RwLockWriteGuard, watch};

/// OAuth providers with file-backed token storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthProvider {
    Claude,
    OpenAi,
}

impl OAuthProvider {
    fn token_filename(self, profile: Option<&str>) -> String {
        let stem = match self {
            Self::Claude => "claude_tokens",
            Self::OpenAi => "openai_tokens",
        };

        match profile {
            Some(profile) => format!("{stem}-{profile}.json"),
            None => format!("{stem}.json"),
        }
    }
}

/// Resolve the OAuth token storage path for a provider and optional profile.
pub fn oauth_token_storage_path(provider: OAuthProvider, profile: Option<&str>) -> PathBuf {
    let home_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    oauth_token_storage_path_in(&home_dir, provider, profile)
}

fn oauth_token_storage_path_in(
    home_dir: &Path,
    provider: OAuthProvider,
    profile: Option<&str>,
) -> PathBuf {
    home_dir
        .join(".tcode")
        .join("auth")
        .join(provider.token_filename(profile))
}

// ---------------------------------------------------------------------------
// Shared OAuthTokens
// ---------------------------------------------------------------------------

/// OAuth token set shared across providers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
    /// Provider-specific extra data (e.g. OpenAI's `chatgpt_account_id`).
    /// Preserved across refreshes. Absent for providers that don't need it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// Buffer time before expiry to trigger refresh (5 minutes in seconds).
const REFRESH_BUFFER_SECS: u64 = 300;

/// Cooldown after a failed refresh before another refresh call is allowed.
const RENEWAL_FAILURE_COOLDOWN: Duration = Duration::from_secs(10);

/// Counter used to build unique temporary token file names within one process.
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_usable(tokens: &OAuthTokens, now: u64) -> bool {
    tokens.expires_at > now
}

fn path_text(path: &Path) -> String {
    match path.to_str() {
        Some(text) => text.to_string(),
        None => format!("{path:?}"),
    }
}

impl OAuthTokens {
    /// Check if the token is expired or will expire within [`REFRESH_BUFFER_SECS`].
    pub fn is_expired_or_expiring(&self) -> bool {
        self.expires_at <= now_secs() + REFRESH_BUFFER_SECS
    }
}

/// Outcome of a token file read.
#[derive(Debug)]
enum DiskTokens {
    Loaded(OAuthTokens),
    NotFound,
    ReadFailed(String),
    InvalidJson(String),
}

impl DiskTokens {
    fn describe(&self, rejected_token: Option<&str>, now: u64) -> String {
        match self {
            Self::NotFound => "file not found".to_string(),
            Self::ReadFailed(detail) => format!("read error: {detail}"),
            Self::InvalidJson(detail) => format!("invalid JSON: {detail}"),
            Self::Loaded(tokens) => {
                let expiry = format!("expires_at {}, current time {now}", tokens.expires_at);
                let same_as_rejected =
                    rejected_token.is_some_and(|rejected| tokens.access_token == rejected);
                match (is_usable(tokens, now), same_as_rejected) {
                    (true, true) => format!(
                        "usable token with the same access token as the rejected token, {expiry}"
                    ),
                    (true, false) => format!("usable token, {expiry}"),
                    (false, true) => format!(
                        "token expired and it is the same access token that the provider rejected, {expiry}"
                    ),
                    (false, false) => format!("token expired, {expiry}"),
                }
            }
        }
    }
}

fn read_tokens_blocking(path: &Path) -> DiskTokens {
    match std::fs::read_to_string(path) {
        Ok(content) => match serde_json::from_str::<OAuthTokens>(&content) {
            Ok(tokens) => DiskTokens::Loaded(tokens),
            Err(err) => DiskTokens::InvalidJson(err.to_string()),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => DiskTokens::NotFound,
        Err(err) => DiskTokens::ReadFailed(err.to_string()),
    }
}

/// Why the token manager renews a token.
#[derive(Clone, Copy)]
enum RenewalKind<'a> {
    Expired,
    RejectedToken(&'a str),
}

impl<'a> RenewalKind<'a> {
    fn operation(self) -> &'static str {
        match self {
            Self::Expired => "expired token renewal",
            Self::RejectedToken(_) => "rejected token renewal",
        }
    }

    fn rejected_token(self) -> Option<&'a str> {
        match self {
            Self::Expired => None,
            Self::RejectedToken(token) => Some(token),
        }
    }

    fn accepts_disk_token(self, disk: &OAuthTokens, memory: &OAuthTokens, now: u64) -> bool {
        if !is_usable(disk, now) {
            return false;
        }
        match self {
            Self::Expired => disk.access_token != memory.access_token,
            Self::RejectedToken(rejected) => disk.access_token != rejected,
        }
    }
}

/// Last failed refresh, shared by all clones of a token manager.
#[derive(Clone)]
struct RenewalFailure {
    at: Instant,
    cause: String,
}

// ---------------------------------------------------------------------------
// TokenRefresher trait — implemented per provider
// ---------------------------------------------------------------------------

/// Provider-specific token refresh logic.
///
/// Implementors supply the HTTP call to the provider's token endpoint and
/// return a new [`OAuthTokens`].
#[async_trait::async_trait]
pub trait TokenRefresher: Send + Sync + 'static {
    /// Refresh tokens using the given HTTP client and current refresh token.
    async fn refresh(&self, client: &reqwest::Client, refresh_token: &str) -> Result<OAuthTokens>;
}

// ---------------------------------------------------------------------------
// Generic TokenManager
// ---------------------------------------------------------------------------

/// Token manager that handles automatic token refresh with double-checked locking.
///
/// Generic over a [`TokenRefresher`] so each provider only needs to supply the
/// refresh logic. Thread-safe and cheaply cloneable.
///
/// Provider modules expose this as `TokenManager` via a type alias.
#[derive(Clone)]
pub struct BaseTokenManager<R: TokenRefresher> {
    tokens: Arc<RwLock<OAuthTokens>>,
    storage_path: PathBuf,
    client: reqwest::Client,
    refresher: Arc<R>,
    renewal_failure: Arc<parking_lot::Mutex<Option<RenewalFailure>>>,
    renewal_failure_cooldown: Duration,
}

impl<R: TokenRefresher> BaseTokenManager<R> {
    /// Create a token manager with file-based persistence.
    pub fn new(tokens: OAuthTokens, path: PathBuf, refresher: R) -> Self {
        Self {
            tokens: Arc::new(RwLock::new(tokens)),
            storage_path: path,
            client: reqwest::Client::new(),
            refresher: Arc::new(refresher),
            renewal_failure: Arc::new(parking_lot::Mutex::new(None)),
            renewal_failure_cooldown: RENEWAL_FAILURE_COOLDOWN,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_renewal_failure_cooldown(mut self, cooldown: Duration) -> Self {
        self.renewal_failure_cooldown = cooldown;
        self
    }

    /// Return a reference to the shared HTTP client.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Return a reference to the tokens lock for provider-specific reads.
    pub fn tokens(&self) -> &Arc<RwLock<OAuthTokens>> {
        &self.tokens
    }

    /// Load tokens from a file, or return `None` if it doesn't exist or is invalid.
    pub fn load_from_file(path: &Path, refresher: R) -> Option<Self> {
        let content = std::fs::read_to_string(path).ok()?;
        let tokens: OAuthTokens = serde_json::from_str(&content).ok()?;
        Some(Self::new(tokens, path.to_path_buf(), refresher))
    }

    /// Save current tokens to the storage file with **0600** permissions.
    pub async fn save_tokens(&self) -> Result<()> {
        let content = {
            let tokens = self.tokens.read().await;
            serde_json::to_string_pretty(&*tokens)?
        };
        let path = self.storage_path.clone();

        // Write in a blocking task so the async runtime is not blocked by file I/O.
        tokio::task::spawn_blocking(move || write_tokens_atomic(&path, content.as_bytes()))
            .await
            .context("save_tokens task panicked")??;

        Ok(())
    }

    /// Get a valid access token, refreshing if necessary.
    pub async fn get_access_token(&self) -> Result<String> {
        {
            let tokens = self.tokens.read().await;
            if !tokens.is_expired_or_expiring() {
                return Ok(tokens.access_token.clone());
            }
        }

        let guard = self.tokens.write().await;
        // Double-check after acquiring write lock (another task may have refreshed).
        if !guard.is_expired_or_expiring() {
            return Ok(guard.access_token.clone());
        }
        self.renew_with_guard(guard, RenewalKind::Expired).await
    }

    /// Renew a token after the provider API rejected `rejected_token`.
    pub async fn renew_access_token(&self, rejected_token: &str) -> Result<String> {
        let guard = self.tokens.write().await;
        if is_usable(&guard, now_secs()) && guard.access_token != rejected_token {
            return Ok(guard.access_token.clone());
        }
        self.renew_with_guard(guard, RenewalKind::RejectedToken(rejected_token))
            .await
    }

    fn shared_handle(&self) -> Self {
        Self {
            tokens: Arc::clone(&self.tokens),
            storage_path: self.storage_path.clone(),
            client: self.client.clone(),
            refresher: Arc::clone(&self.refresher),
            renewal_failure: Arc::clone(&self.renewal_failure),
            renewal_failure_cooldown: self.renewal_failure_cooldown,
        }
    }

    async fn read_disk_tokens(&self) -> DiskTokens {
        let path = self.storage_path.clone();
        match tokio::task::spawn_blocking(move || read_tokens_blocking(&path)).await {
            Ok(outcome) => outcome,
            Err(err) => DiskTokens::ReadFailed(format!("token file read task failed: {err}")),
        }
    }

    fn active_renewal_failure(&self) -> Option<RenewalFailure> {
        let failure = self.renewal_failure.lock();
        failure
            .as_ref()
            .filter(|failure| failure.at.elapsed() < self.renewal_failure_cooldown)
            .cloned()
    }

    fn record_renewal_failure(&self, cause: String) {
        *self.renewal_failure.lock() = Some(RenewalFailure {
            at: Instant::now(),
            cause,
        });
    }

    fn clear_renewal_failure(&self) {
        *self.renewal_failure.lock() = None;
    }

    fn renewal_error(
        &self,
        kind: RenewalKind<'_>,
        cause: &str,
        disk: &DiskTokens,
        now: u64,
    ) -> String {
        format!(
            "{} failed: {}. Token file: {}. Disk token: {}. No second refresh was attempted. Another process may be renewing the same token file; retry after that process finishes, or authenticate again if the problem continues.",
            kind.operation(),
            cause,
            path_text(&self.storage_path),
            disk.describe(kind.rejected_token(), now),
        )
    }

    fn apply_disk_token(
        &self,
        disk_tokens: &OAuthTokens,
        memory: &mut OAuthTokens,
        kind: RenewalKind<'_>,
        now: u64,
    ) -> Option<String> {
        if kind.accepts_disk_token(disk_tokens, memory, now) {
            let access_token = disk_tokens.access_token.clone();
            *memory = disk_tokens.clone();
            self.clear_renewal_failure();
            tracing::info!(
                path = ?self.storage_path,
                operation = kind.operation(),
                "Adopted a usable token from the token file"
            );
            return Some(access_token);
        }
        if !is_usable(disk_tokens, now)
            && *disk_tokens != *memory
            && disk_tokens.expires_at >= memory.expires_at
        {
            *memory = disk_tokens.clone();
        }
        None
    }

    async fn renew_with_guard<'a>(
        &self,
        mut guard: RwLockWriteGuard<'a, OAuthTokens>,
        kind: RenewalKind<'_>,
    ) -> Result<String> {
        let disk = self.read_disk_tokens().await;
        let now = now_secs();

        if let DiskTokens::Loaded(disk_tokens) = &disk
            && let Some(access_token) = self.apply_disk_token(disk_tokens, &mut guard, kind, now)
        {
            return Ok(access_token);
        }

        if let Some(failure) = self.active_renewal_failure() {
            let message = self.renewal_error(kind, &failure.cause, &disk, now);
            tracing::warn!("{message}");
            return Err(anyhow::anyhow!(message));
        }

        tracing::info!(operation = kind.operation(), "Refreshing access token...");
        match self
            .refresher
            .refresh(&self.client, &guard.refresh_token)
            .await
        {
            Ok(mut new_tokens) => {
                // Preserve account_id from the base token if the refresher did not set one.
                if new_tokens.account_id.is_none() {
                    new_tokens.account_id = guard.account_id.clone();
                }
                let access_token = new_tokens.access_token.clone();
                *guard = new_tokens;
                // Release lock before saving.
                drop(guard);
                self.save_tokens().await?;
                self.clear_renewal_failure();
                tracing::info!("Token refreshed successfully");
                Ok(access_token)
            }
            Err(err) => {
                let cause = err.to_string();
                self.record_renewal_failure(cause.clone());
                let disk_after = self.read_disk_tokens().await;
                let now_after = now_secs();
                if let DiskTokens::Loaded(disk_tokens) = &disk_after
                    && let Some(access_token) =
                        self.apply_disk_token(disk_tokens, &mut guard, kind, now_after)
                {
                    return Ok(access_token);
                }
                let message = self.renewal_error(kind, &cause, &disk_after, now_after);
                tracing::warn!("{message}");
                Err(anyhow::anyhow!(message))
            }
        }
    }
}

fn temp_token_path(path: &Path) -> PathBuf {
    let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = OsString::from(".");
    match path.file_name() {
        Some(file_name) => name.push(file_name),
        None => name.push("tokens.json"),
    }
    name.push(format!(".tmp-{pid}-{counter}"));
    match path.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

fn open_temp_file(temp_path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp_path)
}

fn create_temp_file(path: &Path) -> Result<(PathBuf, std::fs::File)> {
    for _ in 0..16 {
        let temp_path = temp_token_path(path);
        match open_temp_file(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to create temporary token file {}",
                        path_text(&temp_path)
                    )
                });
            }
        }
    }
    Err(anyhow::anyhow!(
        "failed to create temporary token file for {}",
        path_text(path)
    ))
}

fn write_and_rename(
    mut file: std::fs::File,
    temp_path: &Path,
    target_path: &Path,
    content: &[u8],
) -> Result<()> {
    file.write_all(content).with_context(|| {
        format!(
            "failed to write temporary token file {}",
            path_text(temp_path)
        )
    })?;
    file.sync_all().with_context(|| {
        format!(
            "failed to sync temporary token file {}",
            path_text(temp_path)
        )
    })?;
    drop(file);
    std::fs::rename(temp_path, target_path).with_context(|| {
        format!(
            "failed to replace {} with {}",
            path_text(target_path),
            path_text(temp_path)
        )
    })?;
    sync_parent_directory(target_path);
    Ok(())
}

fn sync_parent_directory(target_path: &Path) {
    let Some(parent) = target_path.parent() else {
        return;
    };
    match std::fs::File::open(parent) {
        Ok(directory) => {
            if let Err(err) = directory.sync_all() {
                tracing::warn!(
                    path = ?parent,
                    error = %err,
                    "Failed to sync token directory"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                path = ?parent,
                error = %err,
                "Failed to open token directory for sync"
            );
        }
    }
}

fn cleanup_temp_file(temp_path: &Path) {
    match std::fs::remove_file(temp_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(
                path = ?temp_path,
                error = %err,
                "Failed to remove temporary token file"
            );
        }
    }
}

fn write_tokens_atomic(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", path_text(parent)))?;
    }
    let (temp_path, file) = create_temp_file(path)?;
    let result = write_and_rename(file, &temp_path, path, content);
    if result.is_err() {
        cleanup_temp_file(&temp_path);
    }
    result
}

impl<R: TokenRefresher> llm_rs::llm::TokenProvider for BaseTokenManager<R> {
    fn get_access_token(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>> {
        let manager = self.shared_handle();
        Box::pin(async move {
            BaseTokenManager::get_access_token(&manager)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn renew_access_token(
        &self,
        rejected_token: &str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>> {
        let manager = self.shared_handle();
        let rejected_token = rejected_token.to_string();
        Box::pin(async move {
            BaseTokenManager::renew_access_token(&manager, &rejected_token)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

// ---------------------------------------------------------------------------
// Subscription rate-limit snapshots
// ---------------------------------------------------------------------------

/// Utilisation percentage at or above which a window is fully consumed.
pub(crate) const EXHAUSTED_UTILIZATION: f64 = 100.0;

/// A single rate-limit window of a subscription.
#[derive(Debug, Clone, PartialEq)]
pub struct RateLimitWindow {
    /// Window label as reported by the provider: `"5h"`, `"7d"`,
    /// `"7d sonnet"`, `"7d opus"`, `"primary"`, `"secondary"`.
    pub name: String,
    /// Percentage of the window capacity consumed (0–100).
    pub utilization: f64,
    /// Moment at which the window resets, if the provider reports one.
    pub reset_at: Option<DateTime<Utc>>,
}

/// Provider-neutral view of a subscription's rate-limit state.
#[derive(Debug, Clone, PartialEq)]
pub struct RateLimitSnapshot {
    /// Windows reported by the provider, in the provider's order.
    pub windows: Vec<RateLimitWindow>,
    /// Whether the provider reports that the subscription is out of quota.
    pub limit_reached: bool,
}

impl RateLimitSnapshot {
    /// Look up one window by its label.
    pub fn window(&self, name: &str) -> Option<&RateLimitWindow> {
        self.windows.iter().find(|window| window.name == name)
    }

    /// Latest reset among windows that are at or over the limit, ignoring
    /// resets that have already passed `now`.
    ///
    /// A request only succeeds again once every exhausted window has reset, so
    /// the latest of them wins. When the provider reports `limit_reached` but no
    /// window reports full utilisation, every window's reset is considered. A
    /// usage snapshot can be minutes old, so a reset in the past says nothing
    /// about the next one and yields `None`.
    pub fn blocking_reset_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut exhausted = self
            .windows
            .iter()
            .filter(|window| window.utilization >= EXHAUSTED_UTILIZATION)
            .peekable();
        let blocking: &mut dyn Iterator<Item = &RateLimitWindow> = if exhausted.peek().is_some() {
            &mut exhausted
        } else if self.limit_reached {
            &mut self.windows.iter()
        } else {
            return None;
        };

        blocking
            .filter_map(|window| window.reset_at)
            .filter(|reset_at| *reset_at > now)
            .max()
    }
}

/// Round a window utilisation to a whole percentage in the 0 to 100 range.
///
/// The usage text and the token limit check both use this value, so the
/// percentage shown and the percentage compared with the limit agree.
pub(crate) fn rounded_percent(utilization: f64) -> u8 {
    if utilization.is_nan() {
        return 0;
    }
    utilization.round().clamp(0.0, 100.0) as u8
}

// ---------------------------------------------------------------------------
// Session token usage limit
// ---------------------------------------------------------------------------

/// Shared handle to the session token usage limit, in percent.
///
/// The server sets the limit, the rate-limit source reads it before each LLM
/// request, and every subagent shares the value through its clone of the
/// source. All clones of a handle point at the same value. A changed limit
/// wakes a running token-limit wait and applies to the next request.
#[derive(Clone)]
pub struct TokenLimit {
    /// Limit percentage, `None` when no limit is set.
    percent: Arc<watch::Sender<Option<u8>>>,
}

impl Default for TokenLimit {
    fn default() -> Self {
        Self {
            percent: Arc::new(watch::channel(None).0),
        }
    }
}

impl TokenLimit {
    /// Store the limit percentage, or `None` to clear the limit.
    ///
    /// The valid range is 1 to 100. A limit of `0` clears the limit, the same
    /// as `None`, and a value above 100 is ignored. Setting the limit that is
    /// already stored wakes no waiter.
    pub fn set(&self, limit: Option<u8>) {
        let limit = match limit {
            Some(percent) if percent > 100 => return,
            Some(0) | None => None,
            Some(percent) => Some(percent),
        };
        self.percent.send_if_modified(|current| {
            if *current == limit {
                false
            } else {
                *current = limit;
                true
            }
        });
    }

    /// The limit percentage, or `None` when no limit is set.
    pub fn get(&self) -> Option<u8> {
        *self.percent.borrow()
    }

    /// The limit changes: yields every change of the limit from now on.
    pub(crate) fn subscribe(&self) -> watch::Receiver<Option<u8>> {
        self.percent.subscribe()
    }
}

// ---------------------------------------------------------------------------
// OAuthTokenManager trait
// ---------------------------------------------------------------------------

/// Common trait for OAuth token managers across providers.
///
/// Extends [`llm_rs::llm::TokenProvider`] with provider-specific
/// HTTP client access and subscription usage fetching.
#[async_trait::async_trait]
pub trait OAuthTokenManager: llm_rs::llm::TokenProvider + Send + Sync {
    /// Return a reference to the shared HTTP client.
    fn client(&self) -> &reqwest::Client;

    /// Fetch the subscription's rate-limit windows.
    ///
    /// Returns `Ok(None)` if the provider exposes no usage data.
    async fn fetch_rate_limit_snapshot(&self) -> Result<Option<RateLimitSnapshot>>;

    /// The one-line usage text for the status line.
    fn format_usage(&self, snapshot: &RateLimitSnapshot) -> String;

    /// The window that represents the session usage: `"5h"` for Claude and
    /// `"primary"` for OpenAI.
    ///
    /// The usage text and the session token usage limit both read this window,
    /// so the percentage reported and the percentage compared to the limit
    /// agree.
    fn usage_window<'a>(&self, snapshot: &'a RateLimitSnapshot) -> Option<&'a RateLimitWindow>;
}

/// [`llm_rs::llm::TokenProvider`] over a token manager shared with the caller.
///
/// Lets the LLM client and the server state work on one token set, so a refresh
/// triggered by either side is visible to both.
#[derive(Clone)]
pub struct SharedTokenProvider(Arc<dyn OAuthTokenManager>);

impl SharedTokenProvider {
    pub fn new(token_manager: Arc<dyn OAuthTokenManager>) -> Self {
        Self(token_manager)
    }
}

impl llm_rs::llm::TokenProvider for SharedTokenProvider {
    fn get_access_token(
        &self,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>> {
        self.0.get_access_token()
    }

    fn renew_access_token(
        &self,
        rejected_token: &str,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send>> {
        self.0.renew_access_token(rejected_token)
    }
}

/// Format the time remaining until a usage window resets as a human-readable string.
///
/// Returns strings like `"2h 13m"`, `"45m"`, `"3h 0m"`, or `"now"` when the
/// reset time is already in the past.
pub(crate) fn format_duration_until(reset_time: DateTime<Utc>) -> String {
    let duration = reset_time.signed_duration_since(Utc::now());

    if duration.num_seconds() <= 0 {
        return "now".to_string();
    }

    let total_minutes = duration.num_minutes();
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;

    if hours > 0 {
        format!("{}h {}m", hours, minutes)
    } else {
        format!("{}m", minutes)
    }
}
