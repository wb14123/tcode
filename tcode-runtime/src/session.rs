use std::fs::{self, Permissions};
use std::io;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use llm_rs::conversation::ConversationSummary;
use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::protocol::RuntimeOwnerKind;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Normal,
    WebOnly,
}

impl SessionMode {
    pub fn label(self) -> &'static str {
        match self {
            SessionMode::Normal => "normal",
            SessionMode::WebOnly => "web-only",
        }
    }

    pub fn is_web_only(self) -> bool {
        matches!(self, SessionMode::WebOnly)
    }
}

/// Lightweight metadata written alongside conversation state for quick access
/// (e.g. session listing) without loading the full state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub description: Option<String>,
    #[serde(default)]
    pub created_at: Option<u64>,
    #[serde(default)]
    pub last_active_at: Option<u64>,
    #[serde(default)]
    pub mode: SessionMode,
    /// Working directory recorded once at first runtime start. `None` for
    /// sessions created before this feature and for web-only sessions.
    #[serde(default)]
    pub cwd: Option<String>,
    /// User-set name. `None` when the session has no name. Independent of
    /// `description`, which stays auto-generated.
    #[serde(default)]
    pub name: Option<String>,
}

/// Maximum number of characters in a user-set session name.
pub const MAX_SESSION_NAME_CHARS: usize = 64;

/// Suffix that marks a branch session name.
const CLONE_NAME_SUFFIX: &str = "-clone";

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_millis() as u64
}

/// Serializes the session-meta read-modify-write within this process only, so
/// a concurrent summary update cannot clobber a just-recorded cwd. This is
/// in-process serialization: the temp+rename update path is not cross-process
/// merge-safe, but the architecture prevents concurrent writers per session.
static META_RMW_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

pub fn read_session_meta(session_dir: &Path) -> Result<Option<SessionMeta>> {
    let path = session_dir.join("session-meta.json");
    match std::fs::read_to_string(&path) {
        Ok(json) => serde_json::from_str::<SessionMeta>(&json)
            .map(Some)
            .with_context(|| format!("failed to parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

pub fn read_session_mode(session_dir: &Path) -> Result<SessionMode> {
    Ok(read_session_meta(session_dir)?
        .map(|meta| meta.mode)
        .unwrap_or_default())
}

fn write_initial_session_meta(session_dir: &Path, mode: SessionMode) -> Result<()> {
    let _guard = META_RMW_LOCK.lock();
    if read_session_meta(session_dir)?.is_some() {
        return Ok(());
    }

    std::fs::create_dir_all(session_dir)
        .with_context(|| format!("failed to create {}", session_dir.display()))?;

    let now = now_millis();
    let meta = SessionMeta {
        description: None,
        created_at: Some(now),
        last_active_at: Some(now),
        mode,
        cwd: None,
        name: None,
    };
    let meta_json = serde_json::to_string_pretty(&meta)?;
    let meta_path = session_dir.join("session-meta.json");

    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&meta_path)
    {
        Ok(mut file) => file
            .write_all(meta_json.as_bytes())
            .with_context(|| format!("failed to write {}", meta_path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_session_meta_retrying(session_dir)?;
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("failed to create {}", meta_path.display())),
    }
}

pub fn ensure_session_mode_initialized(session_dir: &Path, mode: SessionMode) -> Result<()> {
    write_initial_session_meta(session_dir, mode)
}

pub fn session_meta_from_summary(
    session_dir: &Path,
    summary: &ConversationSummary,
    default_mode: SessionMode,
) -> Result<SessionMeta> {
    let existing = read_session_meta(session_dir)?;
    let now = now_millis();
    let mode = existing
        .as_ref()
        .map(|meta| meta.mode)
        .unwrap_or(default_mode);
    Ok(SessionMeta {
        description: summary
            .description
            .clone()
            .or_else(|| existing.as_ref().and_then(|meta| meta.description.clone())),
        created_at: summary
            .created_at
            .or_else(|| existing.as_ref().and_then(|meta| meta.created_at))
            .or(Some(now)),
        last_active_at: summary.last_active_at.or(Some(now)),
        mode,
        cwd: existing.as_ref().and_then(|meta| meta.cwd.clone()),
        name: existing.as_ref().and_then(|meta| meta.name.clone()),
    })
}

/// Write the session meta through a temp file plus rename, so a reader never
/// sees a partial file. Callers hold [`META_RMW_LOCK`].
fn write_session_meta_atomic(session_dir: &Path, meta: &SessionMeta) -> Result<()> {
    let meta_json = serde_json::to_string_pretty(meta)?;
    let temp_nonce: u64 = rand::rng().random();
    let meta_tmp = session_dir.join(format!(
        "session-meta.json.{}.{}.tmp",
        std::process::id(),
        temp_nonce
    ));
    let meta_target = session_dir.join("session-meta.json");
    std::fs::write(&meta_tmp, meta_json)
        .with_context(|| format!("failed to write {}", meta_tmp.display()))?;
    if let Err(e) = std::fs::rename(&meta_tmp, &meta_target) {
        if let Err(cleanup_err) = std::fs::remove_file(&meta_tmp) {
            tracing::warn!(
                temp_file = %meta_tmp.display(),
                error = %cleanup_err,
                "failed to remove session metadata temp file after rename failure"
            );
        }
        return Err(e).with_context(|| format!("failed to rename {}", meta_target.display()));
    }
    Ok(())
}

pub fn update_session_meta_from_summary(
    session_dir: &Path,
    summary: &ConversationSummary,
    default_mode: SessionMode,
) -> Result<SessionMeta> {
    let _guard = META_RMW_LOCK.lock();
    std::fs::create_dir_all(session_dir)
        .with_context(|| format!("failed to create {}", session_dir.display()))?;
    let meta = session_meta_from_summary(session_dir, summary, default_mode)?;
    write_session_meta_atomic(session_dir, &meta)?;
    Ok(meta)
}

/// Record the session's working directory in the session meta, once.
///
/// Returns the effective recorded cwd: the freshly recorded value, the
/// pre-existing value when the record-once invariant skips the write, or
/// `None` when nothing was recorded (non-UTF-8 `cwd` skipped, or the meta
/// file vanished mid-flight).
///
/// No-op when the meta already records a cwd (the "record once" invariant).
/// When the meta file is missing, a new one is created containing only the
/// cwd (mode defaults to [`SessionMode::Normal`]), tolerating a concurrent
/// creation race the same way [`write_initial_session_meta`] does. Otherwise
/// the cwd is set on the existing meta and written back atomically (temp file
/// + rename).
///
/// A non-UTF-8 `cwd` is logged and skipped: a weird path must never fail
/// session startup.
pub fn record_session_cwd_if_missing(session_dir: &Path, cwd: &Path) -> Result<Option<String>> {
    let _guard = META_RMW_LOCK.lock();
    let cwd_str = match tcode_encoding::path_to_str(cwd) {
        Ok(s) => s.to_string(),
        Err(e) => {
            tracing::warn!(
                path = ?cwd,
                error = %e,
                "skipping session cwd record: path is not valid UTF-8"
            );
            return Ok(None);
        }
    };

    std::fs::create_dir_all(session_dir)
        .with_context(|| format!("failed to create {}", session_dir.display()))?;

    let meta_path = session_dir.join("session-meta.json");
    // Retry-tolerant read: a concurrent creator may have created the file but
    // not yet finished writing it, which would otherwise surface as a spurious
    // parse error (empty/partial file).
    let mut existing = read_session_meta_retrying(session_dir)?;
    if existing.is_none() {
        // Meta file missing: create one containing only the cwd. A concurrent
        // creator may win the create_new race; re-read it and fall through.
        let meta = SessionMeta {
            description: None,
            created_at: None,
            last_active_at: None,
            mode: SessionMode::Normal,
            cwd: Some(cwd_str.clone()),
            name: None,
        };
        let meta_json = serde_json::to_string_pretty(&meta)?;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&meta_path)
        {
            Ok(mut file) => {
                file.write_all(meta_json.as_bytes())
                    .with_context(|| format!("failed to write {}", meta_path.display()))?;
                return Ok(Some(cwd_str));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // A concurrent creator won the race; pick up its meta (it may
                // still be mid-write, so retry briefly).
                existing = read_session_meta_retrying(session_dir)?;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("failed to create {}", meta_path.display()));
            }
        }
    }

    // Record once: never overwrite an existing cwd.
    let Some(mut meta) = existing else {
        // The meta file vanished between our reads; nothing was recorded.
        return Ok(None);
    };
    if let Some(recorded) = meta.cwd {
        return Ok(Some(recorded));
    }
    meta.cwd = Some(cwd_str.clone());

    write_session_meta_atomic(session_dir, &meta)?;
    Ok(Some(cwd_str))
}

/// Check a trimmed, non-empty session name.
fn validate_session_name(name: &str) -> Result<()> {
    if name.chars().count() > MAX_SESSION_NAME_CHARS {
        bail!("session name is too long (maximum {MAX_SESSION_NAME_CHARS} characters)");
    }
    if name.chars().any(char::is_control) {
        bail!("session name must not contain control characters");
    }
    Ok(())
}

/// Set or clear the user-visible session name.
///
/// The input is trimmed. An empty or whitespace-only input clears the name.
/// The meta file is created when it is missing. A validation error is returned
/// unchanged, so the caller can show its text to the user.
pub fn set_session_name(session_dir: &Path, name: Option<&str>) -> Result<()> {
    let name = name.map(str::trim).filter(|name| !name.is_empty());
    if let Some(name) = name {
        validate_session_name(name)?;
    }

    let _guard = META_RMW_LOCK.lock();
    std::fs::create_dir_all(session_dir)
        .with_context(|| format!("failed to create {}", session_dir.display()))?;
    let mut meta = match read_session_meta_retrying(session_dir)? {
        Some(meta) => meta,
        None => SessionMeta {
            description: None,
            created_at: None,
            last_active_at: None,
            mode: SessionMode::Normal,
            cwd: None,
            name: None,
        },
    };
    meta.name = name.map(str::to_string);
    write_session_meta_atomic(session_dir, &meta)
}

/// Name for a session branched off a named session.
///
/// The base text is truncated on a character boundary, so the result fits
/// [`MAX_SESSION_NAME_CHARS`].
pub fn clone_session_name(source: &str) -> String {
    let keep = MAX_SESSION_NAME_CHARS - CLONE_NAME_SUFFIX.chars().count();
    let mut name: String = source.chars().take(keep).collect();
    name.push_str(CLONE_NAME_SUFFIX);
    name
}

/// Re-read the session meta, tolerating a brief window in which a concurrent
/// creator has created the file but not yet finished writing it.
///
/// Only serde parse errors are retried (the create-then-write window), bounded
/// to ~50ms total; IO errors fail fast. `NotFound` is not an error —
/// [`read_session_meta`] returns `Ok(None)` for it.
///
/// Note: callers hold [`META_RMW_LOCK`] while this runs, so the retry loop may
/// sleep under the lock for up to ~50ms — only when the meta stays permanently
/// partial (e.g. a creator that crashed mid-write).
fn read_session_meta_retrying(session_dir: &Path) -> Result<Option<SessionMeta>> {
    const RETRY_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);
    let deadline = std::time::Instant::now() + RETRY_WINDOW;
    loop {
        match read_session_meta(session_dir) {
            Ok(meta) => return Ok(meta),
            Err(e) => {
                if e.downcast_ref::<serde_json::Error>().is_some()
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// Returns the base path for all sessions: ~/.tcode/sessions/
pub fn base_path() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("Could not find home directory")?
        .join(".tcode")
        .join("sessions"))
}

/// Returns the live CLI session index, creating it with mode 0700 when missing.
pub fn live_dir() -> Result<PathBuf> {
    let dir = dirs::home_dir()
        .context("Could not find home directory")?
        .join(".tcode/live");
    create_live_dir(&dir)?;
    Ok(dir)
}

fn create_live_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("Failed to create live session index {dir:?}"))
}

pub fn live_link_path(session_id: &str) -> Result<PathBuf> {
    validate_session_id(session_id)?;
    Ok(live_dir()?.join(session_id))
}

pub fn should_register_live_link(owner_kind: RuntimeOwnerKind) -> bool {
    owner_kind == RuntimeOwnerKind::Cli
}

pub fn register_live_link(session_dir: &Path) -> Result<()> {
    register_live_link_at(&live_dir()?, session_dir)
}

pub fn register_live_link_at(live_dir: &Path, session_dir: &Path) -> Result<()> {
    let link = live_link_at(live_dir, session_dir)?;
    create_live_dir(live_dir)?;
    unregister_live_link_at(live_dir, session_dir)?;
    symlink(session_dir, &link)
        .with_context(|| format!("Failed to create live session link {link:?}"))
}

pub fn unregister_live_link(session_dir: &Path) -> Result<()> {
    unregister_live_link_at(&live_dir()?, session_dir)
}

pub fn unregister_live_link_at(live_dir: &Path, session_dir: &Path) -> Result<()> {
    let link = live_link_at(live_dir, session_dir)?;
    match fs::remove_file(&link) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to remove live session link {link:?}"))
        }
    }
}

fn live_link_at(live_dir: &Path, session_dir: &Path) -> Result<PathBuf> {
    let session_id = session_dir
        .file_name()
        .and_then(|name| name.to_str())
        .context("Session directory must end in a UTF-8 session ID")?;
    validate_session_id(session_id)?;
    Ok(live_dir.join(session_id))
}

pub(crate) struct LiveLinkCleanup {
    live_dir: PathBuf,
    session_dir: PathBuf,
}

impl LiveLinkCleanup {
    pub(crate) fn new(live_dir: PathBuf, session_dir: PathBuf) -> Self {
        Self {
            live_dir,
            session_dir,
        }
    }
}

impl Drop for LiveLinkCleanup {
    fn drop(&mut self) {
        if let Err(error) = unregister_live_link_at(&self.live_dir, &self.session_dir) {
            tracing::warn!(session_dir = ?self.session_dir, %error, "Failed to remove live session link");
        }
    }
}

/// Returns the base path for the content-addressed Lua module cache:
/// ~/.tcode/cache/, created with 0700 permissions on demand.
///
/// The cache is disposable: its contents may be safely deleted manually at
/// any time and are recreated on demand by the next invocation that needs
/// them. Only the cache root itself is set to 0700; entry and temp dirs
/// below it rely on the root's permissions for protection.
pub fn cache_path() -> Result<PathBuf> {
    let cache_dir = dirs::home_dir()
        .context("Could not find home directory")?
        .join(".tcode")
        .join("cache");
    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("Failed to create cache directory {:?}", cache_dir))?;
    fs::set_permissions(&cache_dir, Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "Failed to set 0700 permissions on cache directory {:?}",
            cache_dir
        )
    })?;
    Ok(cache_dir)
}

/// Generate a unique 8-character session ID (lowercase alphanumeric)
pub fn generate_session_id() -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..8)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

/// Generate a session ID that doesn't collide with existing sessions
/// in `base_dir` or (optionally) `trash_dir`. Retries up to 64 times.
/// Returns the generated ID on success, or an error if all attempts collide.
pub fn generate_unique_session_id(base_dir: &Path, trash_dir: Option<&Path>) -> Result<String> {
    for _ in 0..64 {
        let id = generate_session_id();
        if !base_dir.join(&id).is_dir() && !trash_dir.is_some_and(|t| t.join(&id).is_dir()) {
            return Ok(id);
        }
    }
    bail!("failed to generate a unique session id after 64 attempts")
}

/// Return true when `session_id` is one generated by tcode.
pub fn is_valid_session_id(session_id: &str) -> bool {
    session_id.len() == 8
        && session_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Return true when `name` is a root session directory name.
pub fn is_root_session_name(name: &str) -> bool {
    is_valid_session_id(name)
}

pub fn validate_session_id(session_id: &str) -> Result<()> {
    if !is_valid_session_id(session_id) {
        bail!("invalid session id: expected 8 lowercase alphanumeric characters");
    }
    Ok(())
}

fn is_safe_subagent_component(component: &str) -> bool {
    let Some(id) = component.strip_prefix("subagent-") else {
        return false;
    };
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn validate_session_path(session_id: &str) -> Result<()> {
    let mut parts = session_id.split('/');
    let Some(root) = parts.next() else {
        bail!("invalid session id: expected a root session id");
    };
    validate_session_id(root)?;
    if parts.any(|part| !is_safe_subagent_component(part)) {
        bail!("invalid session id: subagent session paths must stay under a valid root session");
    }
    Ok(())
}

/// List all session directories under ~/.tcode/sessions/
pub fn list_sessions() -> io::Result<Vec<String>> {
    let base = base_path().map_err(|e| io::Error::new(io::ErrorKind::NotFound, e))?;
    if !base.exists() {
        return Ok(vec![]);
    }
    let mut sessions = vec![];
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
            && is_valid_session_id(name)
        {
            sessions.push(name.to_string());
        }
    }
    Ok(sessions)
}

/// List valid session IDs from an arbitrary base directory.
/// Returns an empty vec if the directory does not exist.
pub fn list_sessions_at(base: &Path) -> io::Result<Vec<String>> {
    if !base.exists() {
        return Ok(vec![]);
    }
    let mut sessions = vec![];
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
            && is_valid_session_id(name)
        {
            sessions.push(name.to_string());
        }
    }
    Ok(sessions)
}

/// Manages session-specific directories and files under ~/.tcode/sessions/<session_id>/
/// Files are created with restricted permissions (0600) in a directory with 0700 permissions.
pub struct Session {
    session_dir: PathBuf,
}

impl Session {
    /// Create a `Session` reference from an existing session directory.
    /// Does not create the directory — it must already exist.
    pub fn with_dir(session_dir: PathBuf) -> Self {
        Self::migrate_legacy_media_dir(&session_dir);
        Self { session_dir }
    }

    /// Create a new session with the given ID.
    /// Creates the session directory with restricted permissions.
    /// Also migrates any legacy `images/` subdirectory to `media/`.
    pub fn new(session_id: String) -> Result<Self> {
        validate_session_path(&session_id)?;
        let base_dir = base_path()?;
        let session_dir = base_dir.join(&session_id);

        // Create base directory if needed
        fs::create_dir_all(&base_dir)
            .with_context(|| format!("Failed to create session base directory {:?}", base_dir))?;
        fs::set_permissions(&base_dir, Permissions::from_mode(0o700))?;

        // Create session directory with restricted permissions
        fs::create_dir_all(&session_dir)
            .with_context(|| format!("Failed to create session directory {:?}", session_dir))?;
        fs::set_permissions(&session_dir, Permissions::from_mode(0o700))?;

        Self::migrate_legacy_media_dir(&session_dir);

        Ok(Self { session_dir })
    }

    /// Create a new session under the given base directory (for per-user isolation).
    /// Same logic as [`Session::new`] but uses `base_dir` instead of calling
    /// [`base_path`].
    pub fn new_at(base_dir: PathBuf, session_id: String) -> Result<Self> {
        validate_session_path(&session_id)?;
        let session_dir = base_dir.join(&session_id);

        fs::create_dir_all(&session_dir)
            .with_context(|| format!("Failed to create session directory {:?}", session_dir))?;
        fs::set_permissions(&session_dir, Permissions::from_mode(0o700))?;

        Self::migrate_legacy_media_dir(&session_dir);

        Ok(Self { session_dir })
    }

    /// If a legacy `images/` subdirectory exists (from before the image→media
    /// rename) and `media/` does not yet exist, rename `images/` → `media/`.
    fn migrate_legacy_media_dir(session_dir: &Path) {
        let legacy = session_dir.join("images");
        let modern = session_dir.join("media");
        if legacy.is_dir() && !modern.exists() {
            match std::fs::rename(&legacy, &modern) {
                Ok(()) => {
                    tracing::info!(
                        "Migrated legacy images/ → media/ for session {:?}",
                        session_dir.file_name()
                    );
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to migrate legacy images/ dir {:?} → {:?}: {e}",
                        legacy,
                        modern
                    );
                }
            }
        }
    }

    pub fn session_dir(&self) -> &PathBuf {
        &self.session_dir
    }

    /// Path for the edit message file (written by nvim, read by edit client)
    pub fn msg_file(&self) -> PathBuf {
        self.session_dir.join("edit-msg.txt")
    }

    /// Path for the display content file (written by server, read by nvim)
    pub fn display_file(&self) -> PathBuf {
        self.session_dir.join("display.jsonl")
    }

    /// Path for the status file (written by server, read by nvim)
    pub fn status_file(&self) -> PathBuf {
        self.session_dir.join("status.txt")
    }

    /// Path for the subscription usage file (written by server, read by nvim)
    pub fn usage_file(&self) -> PathBuf {
        self.session_dir.join("usage.txt")
    }

    /// Path for the token usage file (written by server, read by nvim)
    pub fn token_usage_file(&self) -> PathBuf {
        self.session_dir.join("token_usage.txt")
    }

    /// Path for the reasoning effort file (written by server, read by nvim)
    pub fn effort_file(&self) -> PathBuf {
        self.session_dir.join("effort.txt")
    }

    /// Path for the session token usage limit file (written by server, read by nvim)
    pub fn token_limit_file(&self) -> PathBuf {
        self.session_dir.join("token_limit.txt")
    }

    /// Path for the socket file
    pub fn socket_path(&self) -> PathBuf {
        self.session_dir.join("server.sock")
    }

    /// Path for a per-tool-call JSONL file (written by server, read by tool-call display)
    pub fn tool_call_file(&self, tool_call_id: &str) -> PathBuf {
        self.session_dir
            .join(format!("tool-call-{}.jsonl", tool_call_id))
    }

    /// Path for a per-tool-call status file (written by server, read by tool-call display)
    pub fn tool_call_status_file(&self, tool_call_id: &str) -> PathBuf {
        self.session_dir
            .join(format!("tool-call-{}-status.txt", tool_call_id))
    }

    /// Path for the conversation state file (persisted LLM conversation)
    pub fn conversation_state_file(&self) -> PathBuf {
        self.session_dir.join("conversation-state.json")
    }

    /// Path for the lightweight session metadata file
    pub fn session_meta_file(&self) -> PathBuf {
        self.session_dir.join("session-meta.json")
    }

    pub fn read_mode(&self) -> Result<SessionMode> {
        read_session_mode(&self.session_dir)
    }

    pub fn ensure_mode_initialized(&self, mode: SessionMode) -> Result<()> {
        ensure_session_mode_initialized(&self.session_dir, mode)
    }

    pub fn update_meta_from_summary(
        &self,
        summary: &ConversationSummary,
        default_mode: SessionMode,
    ) -> Result<SessionMeta> {
        update_session_meta_from_summary(&self.session_dir, summary, default_mode)
    }

    /// Path for stdout log (captures injected stdout from tools like proxychains)
    pub fn stdout_log(&self) -> PathBuf {
        self.session_dir.join("stdout.log")
    }

    /// Path for stderr log (captures injected stderr from tools like proxychains)
    pub fn stderr_log(&self) -> PathBuf {
        self.session_dir.join("stderr.log")
    }

    // ------------------------------------------------------------------
    // Media support
    // ------------------------------------------------------------------

    /// Maximum upload size for media files (20 MB).
    const MAX_UPLOAD_SIZE: usize = 20 * 1024 * 1024;

    /// Path to the `media/` subdirectory for this session.
    pub fn media_dir(&self) -> PathBuf {
        self.session_dir.join("media")
    }

    /// Create the `media/` subdirectory with `0o700` permissions.
    pub fn create_media_dir(&self) -> Result<()> {
        let dir = self.media_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create media directory {:?}", dir))?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))
            .with_context(|| format!("Failed to set permissions on {:?}", dir))?;
        Ok(())
    }

    /// Save raw media bytes into `media/`.
    ///
    /// The bytes are processed through the resize/compression pipeline (which
    /// determines the actual output format).  The returned filename always
    /// uses the extension produced by the pipeline.
    ///
    /// Returns `(relative_filename, media_type)` — e.g.
    /// `("a1b2c3d4.png", "image/png")`.
    pub fn save_image_data(&self, data: &[u8]) -> Result<(String, String)> {
        if data.len() > Self::MAX_UPLOAD_SIZE {
            bail!(
                "Media data too large: {} bytes (max {} MB)",
                data.len(),
                Self::MAX_UPLOAD_SIZE / (1024 * 1024)
            );
        }

        let (processed, media_type, ext) = llm_rs::media::process_image(data)?;

        let filename = format!("{}.{}", uuid::Uuid::new_v4(), ext);
        let dest = self.media_dir().join(&filename);

        std::fs::write(&dest, &processed)
            .with_context(|| format!("Failed to write media file: {}", dest.display()))?;
        std::fs::set_permissions(&dest, Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to set permissions on {:?}", dest))?;

        Ok((filename, media_type))
    }

    /// Save raw media bytes into `media/`, auto-detecting PDF vs image.
    ///
    /// If the data starts with `%PDF-` magic bytes, it is validated via
    /// [`llm_rs::media::validate_pdf`] and saved directly with a `.pdf`
    /// extension.  Otherwise processing is delegated to [`save_image_data`].
    ///
    /// Returns `(relative_filename, media_type)`.
    pub fn save_media_data(&self, data: &[u8]) -> Result<(String, String)> {
        const PDF_MAGIC: &[u8] = b"%PDF-";

        if data.len() > Self::MAX_UPLOAD_SIZE {
            bail!(
                "Media data too large: {} bytes (max {} MB)",
                data.len(),
                Self::MAX_UPLOAD_SIZE / (1024 * 1024)
            );
        }

        if data.len() >= PDF_MAGIC.len() && &data[..PDF_MAGIC.len()] == PDF_MAGIC {
            // PDF — validate then save raw bytes
            llm_rs::media::validate_pdf(data)?;

            let filename = format!("{}.pdf", uuid::Uuid::new_v4());
            let dest = self.media_dir().join(&filename);

            std::fs::write(&dest, data)
                .with_context(|| format!("Failed to write media file: {}", dest.display()))?;
            std::fs::set_permissions(&dest, Permissions::from_mode(0o600))
                .with_context(|| format!("Failed to set permissions on {:?}", dest))?;

            Ok((filename, "application/pdf".to_string()))
        } else {
            self.save_image_data(data)
        }
    }

    /// Get the absolute path for a relative media filename (e.g. `"uuid.png"`).
    pub fn media_absolute_path(&self, relative_path: &str) -> PathBuf {
        self.media_dir().join(relative_path)
    }
}
