use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use fs2::FileExt;
use futures::{SinkExt, Stream, StreamExt};
use llm_rs::conversation::{
    BroadcastMessage, ConversationClient, ConversationManager, ConversationOptions,
    ConversationState, Message, MessageEndStatus, RateLimitKind, UniqueId, UniqueIdGenerator,
    create_continue_subagent_tool, create_subagent_tool, format_subagent_result,
};
use llm_rs::llm::{ChatOptions, LLM};
use llm_rs::permission::{
    KEY_HOSTNAME, KEY_PATH, PermissionKey, PermissionScope, SCOPE_FILE_READ, SCOPE_FILE_WRITE,
    SCOPE_WEB_FETCH, WILDCARD_VALUE,
};
use llm_rs::tool::{ContainerConfig, Tool};
use sha2::Digest;
use subtle::ConstantTimeEq;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_util::codec::{Framed, LengthDelimitedCodec};
use tools::image_gen::ImageGenerationMode;

use crate::protocol::{
    ClientKind, ClientLeaseInfo, ClientMessage, RuntimeOwnerKind, ServerMessage,
    SessionRuntimeInfo, lease_timeout_duration,
};
use crate::session::{
    LiveLinkCleanup, SessionMode, is_root_session_name, live_dir, record_session_cwd_if_missing,
    register_live_link, set_session_name, should_register_live_link, unregister_live_link,
    update_session_meta_from_summary,
};
use crate::system_prompt::tcode_system_prompt_builder;

/// Shared map from tool_call_id -> ConversationClient that owns the tool.
/// Populated by event writers on ToolMessageStart, cleaned up on ToolMessageEnd.
type ToolClientMap = Arc<parking_lot::Mutex<HashMap<String, Arc<ConversationClient>>>>;

/// Per-tool-call tracking state used by the event writer.
struct ToolCallState {
    file_path: PathBuf,
    status_file_path: PathBuf,
    display_preview_chars: usize,
    display_preview_finished: bool,
}

/// Per-subagent tracking state used by the event writer.
struct SubAgentState {
    status_file_path: PathBuf,
    task_handle: JoinHandle<()>,
}

const PREVIEW_MAX_CHARS: usize = 200;
const FTS_INDEX_RATE_LIMIT: Duration = Duration::from_secs(10);
const LEASE_PRUNE_INTERVAL: Duration = Duration::from_secs(5);
const SOCKET_START_LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Debug)]
struct SocketStartLock {
    file: std::fs::File,
    path: PathBuf,
}

impl Drop for SocketStartLock {
    fn drop(&mut self) {
        if let Err(e) = self.file.unlock() {
            tracing::warn!(lock = %self.path.display(), error = %e, "failed to unlock runtime socket start lock");
        }
    }
}

fn socket_start_lock_path(socket_path: &Path) -> Result<PathBuf> {
    if let Some(file_name) = socket_path.file_name() {
        let file_name = tcode_encoding::path_to_str(Path::new(file_name))?;
        Ok(socket_path.with_file_name(format!("{file_name}.lock")))
    } else {
        Ok(socket_path.with_extension("lock"))
    }
}

async fn acquire_socket_start_lock(socket_path: &Path) -> Result<SocketStartLock> {
    let lock_path = socket_start_lock_path(socket_path)?;
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create runtime socket lock directory {:?}",
                parent
            )
        })?;
    }

    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("Failed to open runtime socket start lock {:?}", lock_path))?;

    loop {
        match file.try_lock_exclusive() {
            Ok(()) => {
                tracing::debug!(lock = %lock_path.display(), "acquired runtime socket start lock");
                return Ok(SocketStartLock {
                    file,
                    path: lock_path,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(SOCKET_START_LOCK_RETRY_DELAY).await;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "Failed to acquire runtime socket start lock {:?}",
                        lock_path
                    )
                });
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ServerRuntimeOptions {
    pub owner_kind: RuntimeOwnerKind,
    pub session_mode: SessionMode,
    pub owner_shutdown_token: String,
    pub lease_timeout: Duration,
}

impl Default for ServerRuntimeOptions {
    fn default() -> Self {
        Self {
            owner_kind: RuntimeOwnerKind::Cli,
            session_mode: SessionMode::Normal,
            owner_shutdown_token: generate_runtime_secret(),
            lease_timeout: lease_timeout_duration(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ClientLeaseRecord {
    pub(crate) client_kind: ClientKind,
    pub(crate) client_label: Option<String>,
    pub(crate) last_heartbeat: Instant,
}

#[derive(Debug)]
pub(crate) struct ClientLeaseTracker {
    leases: parking_lot::Mutex<HashMap<String, ClientLeaseRecord>>,
    lease_timeout: Duration,
}

impl ClientLeaseTracker {
    pub(crate) fn new(lease_timeout: Duration) -> Self {
        Self {
            leases: parking_lot::Mutex::new(HashMap::new()),
            lease_timeout,
        }
    }

    pub(crate) fn register(
        &self,
        client_kind: ClientKind,
        client_label: Option<String>,
        now: Instant,
    ) -> String {
        self.prune_expired(now);
        let client_id = generate_runtime_secret();
        self.leases.lock().insert(
            client_id.clone(),
            ClientLeaseRecord {
                client_kind,
                client_label: client_label.clone(),
                last_heartbeat: now,
            },
        );
        tracing::debug!(
            client_id,
            ?client_kind,
            client_label = client_label.as_deref().unwrap_or(""),
            "registered client lease"
        );
        client_id
    }

    pub(crate) fn heartbeat(&self, client_id: &str, now: Instant) -> bool {
        let timeout = self.lease_timeout;
        let mut leases = self.leases.lock();
        let Some(lease) = leases.get_mut(client_id) else {
            return false;
        };
        if now.duration_since(lease.last_heartbeat) > timeout {
            leases.remove(client_id);
            return false;
        }
        lease.last_heartbeat = now;
        true
    }

    pub(crate) fn detach(&self, client_id: &str) -> bool {
        if let Some(record) = self.leases.lock().remove(client_id) {
            tracing::debug!(
                client_id,
                client_kind = ?record.client_kind,
                client_label = record.client_label.as_deref().unwrap_or(""),
                "detached client lease"
            );
            true
        } else {
            false
        }
    }

    pub(crate) fn prune_expired(&self, now: Instant) -> usize {
        let timeout = self.lease_timeout;
        let mut leases = self.leases.lock();
        let before = leases.len();
        leases.retain(|_, lease| now.duration_since(lease.last_heartbeat) <= timeout);
        before.saturating_sub(leases.len())
    }

    pub(crate) fn active_count(&self, now: Instant) -> usize {
        let timeout = self.lease_timeout;
        let mut leases = self.leases.lock();
        leases.retain(|_, lease| now.duration_since(lease.last_heartbeat) <= timeout);
        leases.len()
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.lease_timeout
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<ClientLeaseRecord> {
        self.leases.lock().values().cloned().collect()
    }
}

#[derive(Debug, Default)]
struct WorkActivityState {
    active_assistants: HashSet<String>,
    active_tools: HashSet<String>,
    active_subagents: HashSet<String>,
}

#[derive(Debug, Default)]
pub(crate) struct WorkActivityTracker {
    state: parking_lot::Mutex<WorkActivityState>,
}

impl WorkActivityTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn assistant_started(&self, conversation_key: impl Into<String>) {
        self.state
            .lock()
            .active_assistants
            .insert(conversation_key.into());
    }

    pub(crate) fn assistant_finished(&self, conversation_key: &str) {
        self.state.lock().active_assistants.remove(conversation_key);
    }

    pub(crate) fn tool_started(&self, tool_call_id: impl Into<String>) {
        self.state.lock().active_tools.insert(tool_call_id.into());
    }

    pub(crate) fn tool_finished(&self, tool_call_id: &str) {
        self.state.lock().active_tools.remove(tool_call_id);
    }

    pub(crate) fn subagent_started(&self, subagent_id: impl Into<String>) {
        self.state
            .lock()
            .active_subagents
            .insert(subagent_id.into());
    }

    pub(crate) fn subagent_finished_or_idle(&self, subagent_id: &str) {
        self.state.lock().active_subagents.remove(subagent_id);
    }

    pub(crate) fn has_active_work(&self) -> bool {
        let state = self.state.lock();
        !state.active_assistants.is_empty()
            || !state.active_tools.is_empty()
            || !state.active_subagents.is_empty()
    }
}

pub(crate) struct EventWriterActivityGuard {
    tracker: Arc<WorkActivityTracker>,
    active_assistants: HashSet<String>,
    active_tools: HashSet<String>,
    active_subagents: HashSet<String>,
}

impl EventWriterActivityGuard {
    pub(crate) fn new(tracker: Arc<WorkActivityTracker>) -> Self {
        Self {
            tracker,
            active_assistants: HashSet::new(),
            active_tools: HashSet::new(),
            active_subagents: HashSet::new(),
        }
    }

    pub(crate) fn assistant_started(&mut self, conversation_key: impl Into<String>) {
        let conversation_key = conversation_key.into();
        self.tracker.assistant_started(conversation_key.clone());
        self.active_assistants.insert(conversation_key);
    }

    pub(crate) fn assistant_finished(&mut self, conversation_key: &str) {
        self.tracker.assistant_finished(conversation_key);
        self.active_assistants.remove(conversation_key);
    }

    pub(crate) fn tool_started(&mut self, tool_call_id: impl Into<String>) {
        let tool_call_id = tool_call_id.into();
        self.tracker.tool_started(tool_call_id.clone());
        self.active_tools.insert(tool_call_id);
    }

    pub(crate) fn tool_finished(&mut self, tool_call_id: &str) {
        self.tracker.tool_finished(tool_call_id);
        self.active_tools.remove(tool_call_id);
    }

    pub(crate) fn subagent_started(&mut self, subagent_id: impl Into<String>) {
        let subagent_id = subagent_id.into();
        self.tracker.subagent_started(subagent_id.clone());
        self.active_subagents.insert(subagent_id);
    }

    pub(crate) fn subagent_finished_or_idle(&mut self, subagent_id: &str) {
        self.tracker.subagent_finished_or_idle(subagent_id);
        self.active_subagents.remove(subagent_id);
    }
}

impl Drop for EventWriterActivityGuard {
    fn drop(&mut self) {
        for conversation_key in self.active_assistants.drain() {
            self.tracker.assistant_finished(&conversation_key);
        }
        for tool_call_id in self.active_tools.drain() {
            self.tracker.tool_finished(&tool_call_id);
        }
        for subagent_id in self.active_subagents.drain() {
            self.tracker.subagent_finished_or_idle(&subagent_id);
        }
    }
}

pub(crate) fn pending_subagent_activity_key(session_dir: &Path, tool_call_id: &str) -> String {
    format!("pending-subagent:{}:{tool_call_id}", session_dir.display())
}

pub(crate) fn assistant_activity_key(session_dir: &Path) -> String {
    format!("assistant:{}", session_dir.display())
}

pub(crate) fn tool_activity_key(session_dir: &Path, tool_call_id: &str) -> String {
    format!("tool:{}:{tool_call_id}", session_dir.display())
}

#[derive(Debug)]
pub(crate) struct WebIdleShutdownPolicy {
    empty_since: Option<Instant>,
    expired_to_empty_pending: bool,
    grace: Duration,
}

impl WebIdleShutdownPolicy {
    pub(crate) fn new(grace: Duration) -> Self {
        Self {
            empty_since: None,
            expired_to_empty_pending: false,
            grace,
        }
    }

    pub(crate) fn should_shutdown_after_prune(
        &mut self,
        active_count: usize,
        expired_to_empty: bool,
        work_in_progress: bool,
        now: Instant,
    ) -> bool {
        if active_count > 0 {
            self.empty_since = None;
            self.expired_to_empty_pending = false;
            return false;
        }

        if expired_to_empty {
            self.expired_to_empty_pending = true;
        }

        if work_in_progress {
            self.empty_since = None;
            return false;
        }

        if self.expired_to_empty_pending {
            return true;
        }

        match self.empty_since {
            Some(empty_since) => now.duration_since(empty_since) >= self.grace,
            None => {
                self.empty_since = Some(now);
                false
            }
        }
    }
}

fn generate_runtime_secret() -> String {
    format!(
        "{}{}{}{}",
        crate::session::generate_session_id(),
        crate::session::generate_session_id(),
        crate::session::generate_session_id(),
        crate::session::generate_session_id()
    )
}

async fn socket_has_listener(socket_path: &Path) -> bool {
    match tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(socket_path)).await {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            tracing::debug!(socket = %socket_path.display(), error = %e, "runtime socket has no listener");
            false
        }
        Err(_) => {
            tracing::debug!(socket = %socket_path.display(), "runtime socket connect timed out");
            true
        }
    }
}

pub struct Server {
    socket_path: PathBuf,
    display_file: PathBuf,
    status_file: PathBuf,
    usage_file: PathBuf,
    effort_file: PathBuf,
    token_limit_file: PathBuf,
    session_dir: PathBuf,
    conversation_state_file: PathBuf,
    llm: Box<dyn LLM>,
    model: String,
    chat_options: ChatOptions,
    max_subagent_depth: usize,
    subagent_model_selection: bool,
    session_usage: Option<auth::SessionUsage>,
    token_limit: Option<auth::TokenLimit>,
    token_limit_lock: Arc<tokio::sync::Mutex<()>>,
    container_config: Option<ContainerConfig>,
    runtime_options: ServerRuntimeOptions,
    supports_media: bool,
}

impl Server {
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_runtime_options(
        socket_path: PathBuf,
        display_file: PathBuf,
        status_file: PathBuf,
        usage_file: PathBuf,
        effort_file: PathBuf,
        session_dir: PathBuf,
        conversation_state_file: PathBuf,
        llm: Box<dyn LLM>,
        model: String,
        chat_options: ChatOptions,
        max_subagent_depth: usize,
        subagent_model_selection: bool,
        session_usage: Option<auth::SessionUsage>,
        token_limit: Option<auth::TokenLimit>,
        container_config: Option<ContainerConfig>,
        runtime_options: ServerRuntimeOptions,
        supports_media: bool,
    ) -> Self {
        let token_limit_file = session_dir.join("token_limit.txt");
        Self {
            socket_path,
            display_file,
            status_file,
            usage_file,
            effort_file,
            token_limit_file,
            session_dir,
            conversation_state_file,
            llm,
            model,
            chat_options,
            max_subagent_depth,
            subagent_model_selection,
            session_usage,
            token_limit,
            token_limit_lock: Arc::new(tokio::sync::Mutex::new(())),
            container_config,
            runtime_options,
            supports_media,
        }
    }

    pub async fn run(
        mut self,
        mut ready_tx: Option<tokio::sync::oneshot::Sender<anyhow::Result<()>>>,
    ) -> Result<()> {
        let bind_result: Result<UnixListener> = async {
            let _socket_start_lock = acquire_socket_start_lock(&self.socket_path).await?;

            if self.socket_path.exists() {
                if socket_has_listener(&self.socket_path).await {
                    anyhow::bail!(
                        "session runtime already active at {:?}; refusing to replace live socket",
                        self.socket_path
                    );
                }

                tracing::debug!(socket = %self.socket_path.display(), "removing stale runtime socket");
                std::fs::remove_file(&self.socket_path).with_context(|| {
                    format!("Failed to remove stale socket {:?}", self.socket_path)
                })?;
            }

            match UnixListener::bind(&self.socket_path) {
                Ok(listener) => Ok(listener),
                Err(e) => {
                    if socket_has_listener(&self.socket_path).await {
                        anyhow::bail!(
                            "session runtime already active at {:?}; refusing to replace live socket",
                            self.socket_path
                        );
                    }
                    Err(e).with_context(|| {
                        format!("Failed to bind Unix socket at {:?}", self.socket_path)
                    })
                }
            }
        }
        .await;

        let listener = match bind_result {
            Ok(l) => l,
            Err(e) => {
                if let Some(tx) = ready_tx.take() {
                    // Send actual error to main; recover error if receiver dropped
                    return match tx.send(Err(e)) {
                        Ok(()) => Ok(()),
                        Err(Err(e)) => Err(e),
                        Err(Ok(())) => unreachable!(),
                    };
                }
                return Err(e);
            }
        };

        if let Err(error) = unregister_live_link(&self.session_dir) {
            tracing::warn!(session_dir = ?self.session_dir, %error, "Failed to remove previous live session link");
        }

        // The token limit lives in this process only. Clear the file of a
        // previous run before the display can read it.
        tokio::fs::write(&self.token_limit_file, "")
            .await
            .with_context(|| {
                format!(
                    "Failed to clear stale token limit file {:?}",
                    self.token_limit_file
                )
            })?;

        let session_usage = self.session_usage.clone();
        let usage_file = self.usage_file.clone();
        let token_limit = self.token_limit.clone();
        let token_limit_file = self.token_limit_file.clone();
        let token_limit_lock = Arc::clone(&self.token_limit_lock);
        let owner_kind = self.runtime_options.owner_kind;
        let session_mode = self.runtime_options.session_mode;
        let owner_shutdown_token = self.runtime_options.owner_shutdown_token.clone();
        let lease_timeout = self.runtime_options.lease_timeout;
        let runtime_id = generate_runtime_secret();

        let cwd = if session_mode.is_web_only() {
            None
        } else {
            Some(std::env::current_dir().context("Failed to get current working directory")?)
        };
        // Record the session's working directory once (never overwritten). A
        // failure must never prevent the server from starting.
        let recorded_cwd = if let Some(cwd) = cwd.as_ref() {
            match record_session_cwd_if_missing(&self.session_dir, cwd) {
                Ok(recorded) => recorded,
                Err(e) => {
                    tracing::warn!(
                        session_dir = %self.session_dir.display(),
                        error = %e,
                        "failed to record session cwd"
                    );
                    None
                }
            }
        } else {
            None
        };
        // Mirror the recorded cwd into the per-project session index so the
        // picker's current-folder view can find this session without scanning
        // every session. Keyed by the *recorded* cwd (the meta file is the
        // source of truth), never by this server's folder. A failure must
        // never prevent the server from starting.
        if let Some(recorded_cwd) = recorded_cwd
            && let Some(session_id) = self.session_dir.file_name().and_then(|name| name.to_str())
            && is_root_session_name(session_id)
            && let Err(e) =
                crate::project::ensure_session_indexed(session_id, Path::new(&recorded_cwd))
        {
            tracing::warn!(
                session_dir = %self.session_dir.display(),
                session_id,
                error = %e,
                "failed to ensure session index entry"
            );
        }
        let permissions_path = if let Some(cwd) = cwd.as_ref() {
            crate::project::project_config_dir(cwd)?.join("permissions.json")
        } else {
            self.session_dir.join("permissions.json")
        };
        let supports_image_generation = self.llm.supports_image_generation();
        let system_prompt_builder = tcode_system_prompt_builder(
            session_mode,
            self.container_config.clone(),
            supports_image_generation,
        );
        let manager = ConversationManager::new_with_system_prompt_builder(
            permissions_path,
            self.container_config.clone(),
            system_prompt_builder,
        );

        // A web-only session may only touch files under its own session dir;
        // the permission manager confines every file_read/file_write path
        // check to that root (normal sessions stay unrestricted).
        let file_root = session_mode.is_web_only().then(|| self.session_dir.clone());
        manager
            .permission_manager()
            .set_file_root(file_root)
            .context("Failed to set the session file-access root")?;

        // Grant session-scoped file_read permission for cwd so it appears
        // in the permission tree and can be revoked by the user.
        if let Some(ref cwd) = cwd {
            let canonical_cwd = tokio::fs::canonicalize(cwd)
                .await
                .context("Failed to canonicalize cwd for permission grant")?;
            let key = PermissionKey {
                tool: SCOPE_FILE_READ.to_string(),
                key: KEY_PATH.to_string(),
                value: tcode_encoding::path_to_str(&canonical_cwd)?.to_string(),
            };
            manager
                .permission_manager()
                .add_permission(key, PermissionScope::Session)
                .context("Failed to add cwd read permission")?;
        }

        // Grant session-scoped file_read + file_write for /dev/null so the
        // agent can use it as a discard sink / empty input without prompting
        // (e.g. `cmd > /dev/null 2>&1`). Same pattern as the cwd read grant
        // above: session-level, visible in the permission tree, and revocable.
        grant_dev_null_default_permissions(manager.permission_manager()).await?;

        // Grant session-scoped web_fetch wildcard permission for web-only
        // sessions so the agent can fetch any hostname without prompting.
        // Follows the same pattern as the cwd read grant above: session-level,
        // visible in the permission tree, and revocable.
        if session_mode.is_web_only() {
            let key = PermissionKey {
                tool: SCOPE_WEB_FETCH.to_string(),
                key: KEY_HOSTNAME.to_string(),
                value: WILDCARD_VALUE.to_string(),
            };
            manager
                .permission_manager()
                .add_permission(key, PermissionScope::Session)
                .context("Failed to add web_fetch wildcard permission")?;
        }

        let model_infos = if self.subagent_model_selection {
            self.llm.available_models()
        } else {
            vec![llm_rs::llm::ModelInfo {
                id: self.model.clone(),
                description: "Same model as parent conversation".into(),
            }]
        };

        let mut skill_warnings: Vec<String> = Vec::new();
        let mut tools_list: Vec<Arc<Tool>> = if session_mode.is_web_only() {
            vec![
                Arc::new(tools::current_time_tool()),
                Arc::new(tools::web_fetch_tool()),
                Arc::new(tools::web_search_tool()),
                Arc::new(create_subagent_tool(&model_infos)),
                Arc::new(create_continue_subagent_tool()),
            ]
        } else {
            let (skills, warnings) = llm_rs::skill::scan_skills();
            skill_warnings = warnings;
            for warning in &skill_warnings {
                tracing::warn!("{}", warning);
            }
            let llm_skills: Vec<_> = skills
                .into_iter()
                .filter(|s| !s.disable_model_invocation)
                .collect();
            let llm_skills = std::sync::Arc::new(llm_skills);

            let mut tools = vec![
                Arc::new(tools::bash_tool()),
                Arc::new(tools::current_time_tool()),
                Arc::new(tools::glob_tool()),
                Arc::new(tools::grep_tool()),
                Arc::new(tools::read_tool()),
                Arc::new(tools::write_tool()),
                Arc::new(tools::edit_tool()),
                Arc::new(tools::web_fetch_tool()),
                Arc::new(tools::web_search_tool()),
                Arc::new(create_subagent_tool(&model_infos)),
                Arc::new(create_continue_subagent_tool()),
            ];
            if !llm_skills.is_empty() {
                tools.push(Arc::new(tools::skill_tool(Arc::clone(&llm_skills))));
            }
            tools
        };
        if supports_image_generation {
            let mode = match session_mode {
                SessionMode::WebOnly => ImageGenerationMode::WebOnly,
                SessionMode::Normal if self.container_config.is_some() => {
                    ImageGenerationMode::Container
                }
                SessionMode::Normal => ImageGenerationMode::Normal,
            };
            tools_list.push(Arc::new(tools::generate_image_tool(mode)));
        }

        let lsp_config_task = if session_mode.is_web_only() {
            None
        } else {
            Some(tokio::spawn(lsp_client::extract_config_from_nvim()))
        };

        // Create session files early so the display nvim (which may already be running)
        // can start watching them before the LSP config await which can take seconds.
        let resuming = self.conversation_state_file.exists();
        if !resuming {
            tokio::fs::write(&self.display_file, "")
                .await
                .with_context(|| {
                    format!("Failed to initialize display file {:?}", self.display_file)
                })?;
            tokio::fs::write(&self.status_file, "Ready")
                .await
                .with_context(|| {
                    format!("Failed to initialize status file {:?}", self.status_file)
                })?;
        }

        // Write the reasoning effort to effort file for status line display.
        // Always written (not gated by resuming) since the config may change between runs.
        let effort_str = self
            .chat_options
            .reasoning_effort
            .as_ref()
            .map(|e| e.as_str())
            .unwrap_or("xhigh");
        tokio::fs::write(&self.effort_file, effort_str)
            .await
            .with_context(|| format!("Failed to write effort file {:?}", self.effort_file))?;

        let lsp_manager = if let Some(lsp_config_task) = lsp_config_task {
            match lsp_config_task.await {
                Ok(Ok(lsp_config)) => {
                    if lsp_config.has_servers() {
                        if let Some(cwd) = cwd.as_ref() {
                            let manager = std::sync::Arc::new(lsp_client::LspManager::new(
                                lsp_config,
                                cwd.clone(),
                            ));
                            tools_list.push(Arc::new(tools::lsp_tool(manager.clone())));
                            Some(manager)
                        } else {
                            None
                        }
                    } else {
                        tracing::info!("No LSP servers configured in nvim");
                        None
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!("Failed to extract LSP config from nvim: {e}");
                    None
                }
                Err(e) => {
                    tracing::warn!("LSP config extraction task panicked: {e}");
                    None
                }
            }
        } else {
            None
        };

        // Write LSP hint file if no servers configured
        if !session_mode.is_web_only() && lsp_manager.is_none() {
            let hint_path = self.session_dir.join("lsp-hint.txt");
            if let Err(e) = tokio::fs::write(
                &hint_path,
                "LSP tools not available. Configure LSP in Neovim for code intelligence.\n\
                 See: https://neovim.io/doc/user/lsp.html",
            )
            .await
            {
                tracing::warn!("Failed to write LSP hint file: {e}");
            }
        }

        let tool_clients: ToolClientMap = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let work_activity = Arc::new(WorkActivityTracker::new());

        // Wire media_dir so the LLM can load/save media files
        self.llm.set_media_dir(Some(self.session_dir.join("media")));

        let conversation_client = if resuming {
            tracing::info!(
                "Resuming conversation from {:?}",
                self.conversation_state_file
            );

            // Load root conversation state
            let state_json = std::fs::read_to_string(&self.conversation_state_file)
                .with_context(|| format!("Failed to read {:?}", self.conversation_state_file))?;
            let root_state: ConversationState = serde_json::from_str(&state_json)
                .with_context(|| "Failed to parse conversation-state.json")?;

            // Resume the full conversation tree (root + all subagents)
            let (_, client, resumed_subagents) = manager.resume_conversation_tree(
                root_state,
                self.llm,
                tools_list,
                ConversationOptions {
                    max_subagent_depth: self.max_subagent_depth,
                    state_dir: Some(self.session_dir.clone()),
                    supports_media: self.supports_media,
                    web_fetch_budget: None,
                    subagent_depth: 0,
                    single_turn: false,
                },
            )?;

            // Close stale pending permission requests from previous session
            manager.permission_manager().close_all_pending();

            // Close stale "running" tool calls and subagents in display files.
            // Synthetic stale-close events reserve ids from the shared session
            // id generator (via each dir's conversation client; no broadcast,
            // no msgs push). The epoch-file protocol ran exactly once — for
            // the ROOT dir, at the very start of resume_conversation_tree —
            // and that single generator is shared by the root and all resumed
            // subagents, so every minted id is above every id already
            // persisted in that dir — no on-disk id scan is needed.
            //
            // INVARIANT: these keys (session_dir + each `sa.state_dir`) must
            // be byte-identical to the paths built by
            // `find_subagent_states` (llm-rs/conversation.rs) and by the
            // recursion in `close_stale_in_dir` — all constructed as
            // `dir.join(entry.file_name())` with no canonicalization. If any
            // side canonicalizes, a resumed subagent would fall into the
            // orphaned-dir branch and mint epoch-0 synthetic ids that could
            // collide with its persisted legacy ids.
            let mut stale_close_clients: HashMap<PathBuf, &ConversationClient> = HashMap::new();
            stale_close_clients.insert(self.session_dir.clone(), client.as_ref());
            for sa in &resumed_subagents {
                stale_close_clients.insert(sa.state_dir.clone(), sa.client.as_ref());
            }
            close_stale_running_items(&self.session_dir, &stale_close_clients)
                .await
                .with_context(|| "Failed to close stale running items on resume")?;

            // Spawn event writers for resumed subagents (appending to existing files)
            for sa in &resumed_subagents {
                tracing::info!(conversation_id = %sa.conversation_id, "Resumed subagent conversation");
                let mgr_clone = Arc::clone(&manager);
                let sa_events = Box::pin(sa.client.subscribe_new());
                let sa_display = sa.state_dir.join("display.jsonl");
                let sa_status = sa.state_dir.join("status.txt");
                let sa_token_usage = sa.state_dir.join("token_usage.txt");
                let sa_dir_clone = sa.state_dir.clone();
                let sa_conv_client = Arc::clone(&sa.client);
                let sa_tool_clients = Arc::clone(&tool_clients);
                let sa_work_activity = Arc::clone(&work_activity);
                tokio::spawn(async move {
                    if let Err(e) = run_event_writer(
                        sa_events,
                        sa_display,
                        sa_status,
                        sa_token_usage,
                        sa_dir_clone,
                        session_mode,
                        Some(mgr_clone),
                        sa_conv_client,
                        sa_tool_clients,
                        sa_work_activity,
                    )
                    .await
                    {
                        tracing::error!(error = %e, "Resumed subagent event writer failed");
                    }
                });
            }

            // Clear stale usage percentage so the status bar doesn't show an
            // outdated "X% used" while we wait for the fresh fetch.
            tokio::fs::write(&self.usage_file, "")
                .await
                .with_context(|| {
                    format!("Failed to clear stale usage file {:?}", self.usage_file)
                })?;

            // Do NOT truncate display.jsonl on resume; subscribe to new events only
            tokio::fs::write(&self.status_file, "Ready")
                .await
                .with_context(|| format!("Failed to write status file {:?}", self.status_file))?;

            let manager_clone = Arc::clone(&manager);
            let events = Box::pin(client.subscribe_new());
            let display_file = self.display_file.clone();
            let status_file = self.status_file.clone();
            let token_usage_file = self.session_dir.join("token_usage.txt");
            let session_dir = self.session_dir.clone();
            let root_client = Arc::clone(&client);
            let tc_map = Arc::clone(&tool_clients);
            let root_work_activity = Arc::clone(&work_activity);
            tokio::spawn(run_event_writer(
                events,
                display_file,
                status_file,
                token_usage_file,
                session_dir,
                session_mode,
                Some(manager_clone),
                root_client,
                tc_map,
                root_work_activity,
            ));

            client
        } else {
            // New conversation path (display.jsonl and status.txt already created above)
            let (_, client) = manager.new_conversation(
                self.llm,
                &self.model,
                tools_list,
                self.chat_options.clone(),
                ConversationOptions {
                    max_subagent_depth: self.max_subagent_depth,
                    state_dir: Some(self.session_dir.clone()),
                    supports_media: self.supports_media,
                    web_fetch_budget: None,
                    subagent_depth: 0, // root conversation depth
                    single_turn: false,
                },
            )?;

            let manager_clone = Arc::clone(&manager);
            let events = Box::pin(client.subscribe());
            let display_file = self.display_file.clone();
            let status_file = self.status_file.clone();
            let token_usage_file = self.session_dir.join("token_usage.txt");
            let session_dir = self.session_dir.clone();
            let root_client = Arc::clone(&client);
            let tc_map = Arc::clone(&tool_clients);
            let root_work_activity = Arc::clone(&work_activity);
            tokio::spawn(run_event_writer(
                events,
                display_file,
                status_file,
                token_usage_file,
                session_dir,
                session_mode,
                Some(manager_clone),
                root_client,
                tc_map,
                root_work_activity,
            ));

            client
        };

        // Broadcast skill shadow warnings to the UI
        for warning in skill_warnings {
            conversation_client.broadcast_system_warning(warning);
        }

        // Shutdown signal
        let (shutdown_tx, _) = broadcast::channel::<()>(1);
        let shutdown_tx = Arc::new(shutdown_tx);
        let socket_path = self.socket_path.clone();
        let lease_tracker = Arc::new(ClientLeaseTracker::new(lease_timeout));

        {
            let idle_leases = Arc::clone(&lease_tracker);
            let idle_shutdown_tx = Arc::clone(&shutdown_tx);
            let idle_manager = Arc::clone(&manager);
            let idle_work_activity = Arc::clone(&work_activity);
            let mut idle_rx = shutdown_tx.subscribe();
            tokio::spawn(async move {
                let mut policy = (owner_kind == RuntimeOwnerKind::Web)
                    .then(|| WebIdleShutdownPolicy::new(lease_timeout));
                loop {
                    tokio::select! {
                        biased;
                        _ = idle_rx.recv() => break,
                        _ = tokio::time::sleep(LEASE_PRUNE_INTERVAL) => {
                            let now = Instant::now();
                            let pruned = idle_leases.prune_expired(now);
                            if pruned > 0 {
                                tracing::debug!(pruned, "pruned expired client leases");
                            }
                            if let Some(policy) = policy.as_mut() {
                                let active_count = idle_leases.active_count(now);
                                let expired_to_empty = pruned > 0 && active_count == 0;
                                let work_in_progress = idle_work_activity.has_active_work()
                                    || !idle_manager.permission_manager().snapshot().pending.is_empty();
                                if policy.should_shutdown_after_prune(active_count, expired_to_empty, work_in_progress, now) {
                                    tracing::info!("web-owned runtime idle timeout reached; shutting down");
                                    if idle_shutdown_tx.send(()).is_err() {
                                        tracing::warn!("shutdown receiver already dropped");
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            });
        }

        // Periodic usage polling (OAuth only, every 5 min)
        if let Some(ref usage) = session_usage {
            let usage = usage.clone();
            let uf = usage_file.clone();
            let mut usage_rx = shutdown_tx.subscribe();
            tokio::spawn(async move {
                // Initial fetch
                write_usage_file(&usage, &uf).await;
                loop {
                    tokio::select! {
                        biased;
                        _ = usage_rx.recv() => break,
                        _ = tokio::time::sleep(tokio::time::Duration::from_secs(300)) => {
                            write_usage_file(&usage, &uf).await;
                        }
                    }
                }
            });
        }

        let live_link_cleanup = if should_register_live_link(owner_kind) {
            match live_dir().and_then(|dir| {
                register_live_link(&self.session_dir)?;
                Ok(LiveLinkCleanup::new(dir, self.session_dir.clone()))
            }) {
                Ok(cleanup) => Some(cleanup),
                Err(error) => {
                    tracing::warn!(session_dir = ?self.session_dir, %error, "Failed to register live session link");
                    None
                }
            }
        } else {
            None
        };

        // Accept loop. Signal startup readiness only after all runtime state is
        // initialized and the socket RPC loop is about to start responding.
        if let Some(tx) = ready_tx.take()
            && tx.send(Ok(())).is_err()
        {
            tracing::debug!("runtime readiness receiver dropped before success signal");
        }
        let mut shutdown_rx = shutdown_tx.subscribe();
        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => break,
                _ = tokio::signal::ctrl_c() => break,
                result = listener.accept() => {
                    let (stream, _) = result?;
                    let context = ClientHandlerContext {
                        conv_client: Arc::clone(&conversation_client),
                        tool_clients: Arc::clone(&tool_clients),
                        shutdown_tx: Arc::clone(&shutdown_tx),
                        manager: Arc::clone(&manager),
                        lease_tracker: Arc::clone(&lease_tracker),
                        owner_kind,
                        session_mode,
                        owner_shutdown_token: owner_shutdown_token.clone(),
                        runtime_id: runtime_id.clone(),
                        session_dir: self.session_dir.clone(),
                        token_limit: token_limit.clone(),
                        token_limit_file: token_limit_file.clone(),
                        token_limit_lock: Arc::clone(&token_limit_lock),
                    };
                    tokio::spawn(handle_client(stream, context));
                }
            }
        }

        // Signal display nvim to quit via status file
        tokio::fs::write(&self.status_file, "Shutdown")
            .await
            .with_context(|| {
                format!("Failed to write shutdown status to {:?}", self.status_file)
            })?;

        // Shutdown LSP servers
        if let Some(manager) = lsp_manager {
            manager.shutdown_all().await;
        }

        drop(live_link_cleanup);
        match std::fs::remove_file(&socket_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to remove socket {:?}", socket_path));
            }
        }
        Ok(())
    }
}

/// Grant session-scoped `file_read` + `file_write` permissions for `/dev/null`
/// so the agent can use it as a discard sink / empty input without prompting
/// (e.g. bash redirects like `cmd > /dev/null 2>&1` or `cat < /dev/null`).
///
/// Follows the same pattern as the cwd read grant: session-level, visible in
/// the permission tree, and revocable by the user. On platforms where
/// `/dev/null` does not exist, logs a warning and skips the grants instead of
/// failing — absence of the null device should never break session startup.
pub(crate) async fn grant_dev_null_default_permissions(
    permission_manager: &llm_rs::permission::PermissionManager,
) -> Result<()> {
    let canonical = match tokio::fs::canonicalize("/dev/null").await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "Failed to canonicalize /dev/null; skipping default null-device grants: {e}"
            );
            return Ok(());
        }
    };
    let value = tcode_encoding::path_to_str(&canonical)?.to_string();
    for scope in [SCOPE_FILE_READ, SCOPE_FILE_WRITE] {
        let key = PermissionKey {
            tool: scope.to_string(),
            key: KEY_PATH.to_string(),
            value: value.clone(),
        };
        if let Err(e) = permission_manager.add_permission(key, PermissionScope::Session) {
            tracing::warn!("Failed to add {scope} permission for /dev/null: {e}");
        }
    }
    Ok(())
}

/// Write the cached subscription usage text to the usage file.
async fn write_usage_file(usage: &auth::SessionUsage, usage_file: &Path) {
    let Some(text) = usage.formatted_usage().await else {
        return;
    };
    if let Err(error) = tokio::fs::write(usage_file, &text)
        .await
        .context("Failed to write usage file")
    {
        tracing::warn!(%error, "Failed to update usage file");
    }
}

/// Reusable event writer that processes conversation events and writes them to display files.
/// Used for both the main conversation (manager = Some) and subagent conversations (manager = None).
/// When manager is Some, SubAgentStart events trigger creation of sub-session directories
/// and spawning of nested event writers for each subagent.
type EventStream =
    Pin<Box<dyn Stream<Item = Result<Arc<BroadcastMessage>, BroadcastStreamRecvError>> + Send>>;

fn format_token_count(n: i32) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        format!("{}", n)
    }
}

/// Write accumulated token usage to a file for the nvim status bar.
///
/// The Anthropic API splits input tokens into three non-overlapping buckets:
/// - `input_tokens`: tokens NOT involved in any cache (not read from, not written to)
/// - `cache_creation_input_tokens`: tokens fully processed AND written to a new cache entry (1.25x cost)
/// - `cache_read_input_tokens`: tokens served from an existing cache (0.1x cost, cheapest)
///
/// Total actual input = input_tokens + cache_creation_input_tokens + cache_read_input_tokens
///
/// We display:
/// - "in" = input_tokens + cache_creation_input_tokens (all tokens actually processed by the model)
/// - "cache read" = cache_read_input_tokens (tokens cheaply served from cache, not reprocessed)
/// - "out" = output_tokens
async fn write_token_usage(
    path: &Path,
    input: i32,
    output: i32,
    cache_creation: i32,
    cache_read: i32,
) -> Result<()> {
    // input + cache_creation = all tokens the model actually processed
    // cache_read = tokens served from cache without reprocessing
    let processed_input = input + cache_creation;
    let content = if cache_read > 0 {
        format!(
            "{} in │ {} cached │ {} out",
            format_token_count(processed_input),
            format_token_count(cache_read),
            format_token_count(output)
        )
    } else {
        format!(
            "{} in │ {} out",
            format_token_count(processed_input),
            format_token_count(output)
        )
    };
    tokio::fs::write(path, content)
        .await
        .context("Failed to write token usage file")
}

fn should_update_session_meta(event: &Message) -> bool {
    matches!(
        event,
        Message::UserMessage { .. }
            | Message::AssistantMessageEnd { .. }
            | Message::ToolMessageEnd { .. }
            | Message::SubAgentEnd { .. }
            | Message::SubAgentTurnEnd { .. }
            | Message::AssistantRequestEnd { .. }
            | Message::UserRequestEnd { .. }
            | Message::ToolCallResolved { .. }
    )
}

fn fts_index_target(session_dir: &Path) -> Option<(PathBuf, String)> {
    let session_id = session_dir.file_name()?.to_str()?;
    if !is_root_session_name(session_id) {
        return None;
    }
    let base = session_dir.parent()?.to_path_buf();
    Some((base, session_id.to_string()))
}

fn spawn_conversation_saved_index(base: PathBuf, session_id: String, id: UniqueId) {
    let handle = tokio::task::spawn_blocking(move || {
        if let Err(e) = crate::fts::index_session(&base, &session_id) {
            tracing::warn!(
                session_id = %session_id,
                base = %base.display(),
                id = %id,
                error = %e,
                "failed to update search index after conversation save"
            );
        }
    });
    std::mem::drop(handle);
}

/// Status file text for a rate limit wait. `None` when the reset timestamp is
/// out of range, so the caller keeps the current status text.
pub(crate) fn rate_limit_status_text(
    reset_at_epoch_secs: i64,
    kind: RateLimitKind,
    limit_percent: Option<u8>,
) -> Option<String> {
    let reset_at =
        chrono::DateTime::from_timestamp(reset_at_epoch_secs, 0)?.with_timezone(&chrono::Local);
    let retry_at = reset_at.format("%Y-%m-%d %H:%M");
    Some(match (kind, limit_percent) {
        (RateLimitKind::TokenLimit, Some(limit)) => {
            format!("Token limit {limit}% reached; retrying at {retry_at}")
        }
        (RateLimitKind::TokenLimit, None) => {
            tracing::warn!("token limit wait reported without a limit percentage");
            format!("Rate limited; retrying at {retry_at}")
        }
        (RateLimitKind::Provider, _) => format!("Rate limited; retrying at {retry_at}"),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_event_writer(
    mut events: EventStream,
    display_file: PathBuf,
    status_file: PathBuf,
    token_usage_file: PathBuf,
    session_dir: PathBuf,
    session_mode: SessionMode,
    manager: Option<Arc<ConversationManager>>,
    conv_client: Arc<ConversationClient>,
    tool_clients: ToolClientMap,
    work_activity: Arc<WorkActivityTracker>,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
    Box::pin(async move {
        let mut tool_calls: HashMap<String, ToolCallState> = HashMap::new();
        let mut subagents: HashMap<String, SubAgentState> = HashMap::new();
        // Maps tool_call_index -> tool_call_id for AssistantToolCallArgChunk routing
        let mut tool_call_index_map: HashMap<usize, String> = HashMap::new();
        let mut is_thinking = false;
        let mut media_gen_count: usize = 0;
        let mut last_fts_index_trigger: Option<Instant> = None;
        let mut activity_guard = EventWriterActivityGuard::new(Arc::clone(&work_activity));

        tracing::debug!("event_writer started");

        while let Some(item) = events.next().await {
            let event = match item {
                Ok(event) => event,
                Err(BroadcastStreamRecvError::Lagged(n)) => {
                    // Known limitation: conversation broadcasts may drop
                    // updates for lagging receivers. The 10k sender buffer
                    // makes this unlikely for normal streamed tool output,
                    // but if this happens display previews and per-tool
                    // detail files may miss chunks. A strict guarantee would
                    // need a backpressured persistence path.
                    tracing::warn!(skipped = n, "broadcast lagged");
                    continue;
                }
            };

            if let Message::ConversationSaved {} = &event.msg {
                let now = Instant::now();
                if last_fts_index_trigger
                    .is_some_and(|last| now.duration_since(last) < FTS_INDEX_RATE_LIMIT)
                {
                    continue;
                }
                if let Some((base, session_id)) = fts_index_target(&session_dir) {
                    last_fts_index_trigger = Some(now);
                    spawn_conversation_saved_index(base, session_id, event.id);
                }
                continue;
            }

            // Status file updates for assistant messages
            if let Message::AssistantMessageStart { .. } = &event.msg {
                activity_guard.assistant_started(assistant_activity_key(&session_dir));
                is_thinking = false;
                tokio::fs::write(&status_file, "Streaming...")
                    .await
                    .context("Failed to write status file")?;
            }
            if matches!(&event.msg, Message::AssistantThinkingChunk { .. }) && !is_thinking {
                is_thinking = true;
                tokio::fs::write(&status_file, "Thinking...")
                    .await
                    .context("Failed to write status file")?;
            }
            if matches!(&event.msg, Message::AssistantMessageChunk { .. }) && is_thinking {
                is_thinking = false;
                tokio::fs::write(&status_file, "Streaming...")
                    .await
                    .context("Failed to write status file")?;
            }
            match &event.msg {
                Message::AssistantToolCallStart {
                    tool_call_id,
                    tool_call_index,
                    tool_name,
                    ..
                } => {
                    activity_guard.tool_started(tool_activity_key(&session_dir, tool_call_id));
                    tracing::debug!(
                        tool_call_id,
                        tool_call_index,
                        tool_name,
                        "AssistantToolCallStart received"
                    );

                    // Create per-tool-call files early so the detail window can
                    // stream args as they arrive.
                    let tc_file = session_dir.join(format!("tool-call-{}.jsonl", tool_call_id));
                    let tc_status =
                        session_dir.join(format!("tool-call-{}-status.txt", tool_call_id));
                    tokio::fs::write(&tc_file, "")
                        .await
                        .context("Failed to create tool call file")?;
                    tokio::fs::write(&tc_status, "Generating")
                        .await
                        .context("Failed to create tool call status file")?;

                    tool_calls.insert(
                        tool_call_id.clone(),
                        ToolCallState {
                            file_path: tc_file.clone(),
                            status_file_path: tc_status,
                            display_preview_chars: 0,
                            display_preview_finished: false,
                        },
                    );
                    tool_call_index_map.insert(*tool_call_index, tool_call_id.clone());

                    // Write to both main display and per-tool-call file
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                    append_event(&tc_file, &event)
                        .await
                        .context("Failed to append tool call start event")?;
                }

                Message::AssistantToolCallArgChunk {
                    tool_call_index, ..
                } => {
                    if let Some(tool_call_id) = tool_call_index_map.get(tool_call_index)
                        && let Some(state) = tool_calls.get(tool_call_id)
                    {
                        // Write to per-tool-call file for streaming display
                        append_event(&state.file_path, &event)
                            .await
                            .context("Failed to append tool call arg chunk")?;
                    }
                    // Always write to main display
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                }

                Message::ToolMessageStart {
                    tool_call_id,
                    tool_name,
                    tool_args,
                    ..
                } => {
                    activity_guard.tool_started(tool_activity_key(&session_dir, tool_call_id));
                    tracing::debug!(
                        tool_call_id,
                        tool_name,
                        tool_args,
                        "ToolMessageStart received"
                    );

                    // If AssistantToolCallStart already created the per-tool-call
                    // files and state, just append the event and update status.
                    // Otherwise create them now (fallback for providers that don't
                    // stream tool call args).
                    let tc_file = session_dir.join(format!("tool-call-{}.jsonl", tool_call_id));
                    if !tool_calls.contains_key(tool_call_id.as_str()) {
                        let tc_status =
                            session_dir.join(format!("tool-call-{}-status.txt", tool_call_id));
                        tokio::fs::write(&tc_file, "")
                            .await
                            .context("Failed to create tool call file")?;
                        tokio::fs::write(&tc_status, "Running")
                            .await
                            .context("Failed to create tool call status file")?;
                        tool_calls.insert(
                            tool_call_id.clone(),
                            ToolCallState {
                                file_path: tc_file.clone(),
                                status_file_path: tc_status,
                                display_preview_chars: 0,
                                display_preview_finished: false,
                            },
                        );
                    } else if let Some(state) = tool_calls.get(tool_call_id) {
                        tokio::fs::write(&state.status_file_path, "Running")
                            .await
                            .context("Failed to update tool call status to Running")?;
                    }

                    // Write event to both main display and per-tool-call file
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                    append_event(&tc_file, &event)
                        .await
                        .context("Failed to append tool call event")?;

                    tool_clients
                        .lock()
                        .insert(tool_call_id.clone(), Arc::clone(&conv_client));
                }

                Message::ToolOutputChunk {
                    tool_call_id,
                    tool_name,
                    content,
                    ..
                } => {
                    let content_text = match content.as_ref() {
                        llm_rs::media::ContentPart::Text(t) => t.as_str(),
                        _ => "",
                    };
                    let tracked = tool_calls.contains_key(tool_call_id.as_str());
                    tracing::debug!(
                        tool_call_id,
                        tracked,
                        content_len = content_text.len(),
                        "ToolOutputChunk received"
                    );
                    if let Some(state) = tool_calls.get_mut(tool_call_id) {
                        append_display_preview_chunk(
                            &display_file,
                            event.id,
                            tool_call_id,
                            tool_name,
                            content_text,
                            state,
                        )
                        .await
                        .context("Failed to append tool call preview chunk to display")?;
                        append_event(&state.file_path, &event)
                            .await
                            .context("Failed to append tool call chunk")?;
                    } else {
                        tracing::warn!(
                            tool_call_id,
                            "ToolOutputChunk for untracked tool call — dropped"
                        );
                    }
                }

                Message::ToolMessageEnd {
                    tool_call_id,
                    end_status,
                    ..
                } => {
                    activity_guard.tool_finished(&tool_activity_key(&session_dir, tool_call_id));
                    activity_guard.subagent_finished_or_idle(&pending_subagent_activity_key(
                        &session_dir,
                        tool_call_id,
                    ));
                    tracing::debug!(tool_call_id, ?end_status, "ToolMessageEnd received");
                    tool_clients.lock().remove(tool_call_id.as_str());
                    if let Some(state) = tool_calls.remove(tool_call_id) {
                        // Write ToolMessageEnd to both files
                        append_event(&display_file, &event)
                            .await
                            .context("Failed to append display event")?;
                        append_event(&state.file_path, &event)
                            .await
                            .context("Failed to append tool call end")?;

                        // Mark the tool call with final status
                        let status_text = match end_status {
                            MessageEndStatus::Succeeded => "Done",
                            MessageEndStatus::Failed => "Failed",
                            MessageEndStatus::Cancelled => "Cancelled",
                            MessageEndStatus::UserDenied => "Denied",
                            MessageEndStatus::Timeout => "Timeout",
                        };
                        tokio::fs::write(&state.status_file_path, status_text)
                            .await
                            .context("Failed to write tool call status")?;
                        tracing::debug!(tool_call_id, status_text, "wrote status to status file");
                    } else {
                        tracing::warn!(
                            tool_call_id,
                            "ToolMessageEnd for untracked tool call — fallback to main display"
                        );
                        // Fallback: write to main display if we missed the start
                        append_event(&display_file, &event)
                            .await
                            .context("Failed to append display event")?;
                    }
                }

                Message::SubAgentStart {
                    tool_call_id,
                    conversation_id,
                    description,
                    ..
                } => {
                    activity_guard.subagent_finished_or_idle(&pending_subagent_activity_key(
                        &session_dir,
                        tool_call_id,
                    ));
                    activity_guard.subagent_started(conversation_id.clone());
                    tracing::debug!(conversation_id, description, "SubAgentStart received");
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent start to display")?;

                    // When we have a manager, create a sub-session and spawn a nested event writer
                    if let Some(ref mgr) = manager {
                        let sa_dir = session_dir.join(format!("subagent-{}", conversation_id));
                        tokio::fs::create_dir_all(&sa_dir)
                            .await
                            .context("Failed to create subagent directory")?;

                        let sa_display = sa_dir.join("display.jsonl");
                        let sa_status = sa_dir.join("status.txt");
                        let sa_token_usage = sa_dir.join("token_usage.txt");
                        tokio::fs::write(&sa_display, "")
                            .await
                            .context("Failed to initialize subagent display file")?;
                        tokio::fs::write(&sa_status, "Running")
                            .await
                            .context("Failed to initialize subagent status file")?;

                        match mgr.get_conversation(conversation_id) {
                            Ok(Some(sa_client)) => {
                                let sa_events = Box::pin(sa_client.subscribe());
                                let sa_status_clone = sa_status.clone();
                                let sa_mgr = Arc::clone(mgr);
                                let sa_tool_clients = Arc::clone(&tool_clients);
                                let sa_conv_client = Arc::clone(&sa_client);
                                let sa_work_activity = Arc::clone(&work_activity);
                                let handle = tokio::spawn(async move {
                                    if let Err(e) = run_event_writer(
                                        sa_events,
                                        sa_display,
                                        sa_status_clone,
                                        sa_token_usage,
                                        sa_dir,
                                        session_mode,
                                        Some(sa_mgr),
                                        sa_conv_client,
                                        sa_tool_clients,
                                        sa_work_activity,
                                    )
                                    .await
                                    {
                                        tracing::error!(error = %e, "Subagent event writer failed");
                                    }
                                });
                                subagents.insert(
                                    conversation_id.clone(),
                                    SubAgentState {
                                        status_file_path: sa_status,
                                        task_handle: handle,
                                    },
                                );
                            }
                            Ok(None) => {
                                tracing::warn!(
                                    conversation_id,
                                    "Subagent conversation not found in manager"
                                );
                            }
                            Err(e) => {
                                tracing::error!(conversation_id, error = %e, "Failed to get subagent conversation");
                            }
                        }
                    }
                }

                Message::SubAgentEnd {
                    conversation_id,
                    end_status,
                    input_tokens,
                    output_tokens,
                    response,
                    ..
                } => {
                    activity_guard.subagent_finished_or_idle(conversation_id);
                    tracing::debug!(
                        conversation_id,
                        ?end_status,
                        response_len = response.len(),
                        input_tokens,
                        output_tokens,
                        "SubAgentEnd received"
                    );

                    // Clean up subagent event writer
                    if let Some(state) = subagents.remove(conversation_id) {
                        tokio::fs::write(&state.status_file_path, "Done")
                            .await
                            .context("Failed to write subagent done status")?;
                        state.task_handle.abort();
                    }

                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent end to display")?;
                }

                Message::SubAgentTurnEnd {
                    conversation_id,
                    end_status,
                    input_tokens,
                    output_tokens,
                    response,
                    ..
                } => {
                    activity_guard.subagent_finished_or_idle(conversation_id);
                    tracing::debug!(
                        conversation_id,
                        ?end_status,
                        response_len = response.len(),
                        input_tokens,
                        output_tokens,
                        "SubAgentTurnEnd received"
                    );

                    // Write status — do NOT abort the event writer or remove from subagents
                    if let Some(state) = subagents.get(conversation_id) {
                        let status_str = match end_status {
                            MessageEndStatus::Cancelled => "Cancelled",
                            _ => "Idle",
                        };
                        tokio::fs::write(&state.status_file_path, status_str)
                            .await
                            .context("Failed to write subagent status")?;
                    }

                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent turn end to display")?;
                }

                Message::SubAgentContinue {
                    tool_call_id,
                    conversation_id,
                    description,
                    ..
                } => {
                    activity_guard.subagent_finished_or_idle(&pending_subagent_activity_key(
                        &session_dir,
                        tool_call_id,
                    ));
                    activity_guard.subagent_started(conversation_id.clone());
                    tracing::debug!(conversation_id, description, "SubAgentContinue received");

                    // Write "Running" status — subagent dir and event writer already exist
                    if let Some(state) = subagents.get(conversation_id) {
                        tokio::fs::write(&state.status_file_path, "Running")
                            .await
                            .context("Failed to write subagent running status")?;
                    }

                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent continue to display")?;
                }

                Message::ToolRequestPermission { tool_call_id, .. } => {
                    if let Some(state) = tool_calls.get(tool_call_id) {
                        tokio::fs::write(&state.status_file_path, "Permission")
                            .await
                            .context("Failed to write tool call permission status")?;
                    }
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                }

                Message::ToolPermissionApproved { tool_call_id, .. } => {
                    if let Some(state) = tool_calls.get(tool_call_id) {
                        tokio::fs::write(&state.status_file_path, "Running")
                            .await
                            .context("Failed to write tool call running status after approval")?;
                    }
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                }

                Message::SubAgentWaitingPermission {
                    conversation_id, ..
                } => {
                    activity_guard.subagent_started(conversation_id.clone());
                    if let Some(state) = subagents.get(conversation_id) {
                        tokio::fs::write(&state.status_file_path, "Permission")
                            .await
                            .context("Failed to write subagent permission status")?;
                    }
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent waiting permission to display")?;
                }

                // Both Approved and Denied resolve a pending permission request
                // and put the subagent back into the Running state. They are
                // handled identically here; the denial is still recorded in
                // `display.jsonl` via `append_event` for audit/replay.
                Message::SubAgentPermissionApproved {
                    conversation_id, ..
                }
                | Message::SubAgentPermissionDenied {
                    conversation_id, ..
                } => {
                    if let Some(state) = subagents.get(conversation_id) {
                        tokio::fs::write(&state.status_file_path, "Running")
                            .await
                            .context("Failed to write subagent running status after permission resolution")?;
                    }
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent permission resolution to display")?;
                }

                Message::SubAgentInputStart { tool_call_id, .. } => {
                    activity_guard.subagent_started(pending_subagent_activity_key(
                        &session_dir,
                        tool_call_id,
                    ));
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent input start to display")?;
                }

                Message::SubAgentInputChunk { .. } => {
                    // Just write to display.jsonl — no per-tool-call file for subagent inputs
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append subagent input chunk to display")?;
                }

                Message::AssistantMessageEnd {
                    aggregate_input_tokens,
                    aggregate_output_tokens,
                    aggregate_cache_creation_tokens,
                    aggregate_cache_read_tokens,
                    ..
                } => {
                    activity_guard.assistant_finished(&assistant_activity_key(&session_dir));
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                    is_thinking = false;
                    media_gen_count = 0;
                    tool_call_index_map.clear();
                    tokio::fs::write(&status_file, "Ready")
                        .await
                        .context("Failed to write status file")?;
                    write_token_usage(
                        &token_usage_file,
                        *aggregate_input_tokens,
                        *aggregate_output_tokens,
                        *aggregate_cache_creation_tokens,
                        *aggregate_cache_read_tokens,
                    )
                    .await?;
                }

                Message::AggregateTokenUpdate {
                    aggregate_input_tokens,
                    aggregate_output_tokens,
                    aggregate_cache_creation_tokens,
                    aggregate_cache_read_tokens,
                } => {
                    write_token_usage(
                        &token_usage_file,
                        *aggregate_input_tokens,
                        *aggregate_output_tokens,
                        *aggregate_cache_creation_tokens,
                        *aggregate_cache_read_tokens,
                    )
                    .await?;
                }

                Message::AssistantMediaGenerating { .. } => {
                    let was_zero = media_gen_count == 0;
                    media_gen_count = media_gen_count.saturating_add(1);
                    if was_zero {
                        tokio::fs::write(&status_file, "Generating media...")
                            .await
                            .context("Failed to write status file")?;
                    }
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                }

                Message::AssistantMediaOutput { .. } => {
                    if media_gen_count == 0 {
                        tracing::warn!("AssistantMediaOutput with no pending media generation");
                    }
                    media_gen_count = media_gen_count.saturating_sub(1);
                    if media_gen_count == 0 {
                        tokio::fs::write(&status_file, "Streaming...")
                            .await
                            .context("Failed to write status file")?;
                    }
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                }

                Message::LLMRateLimited {
                    reset_at_epoch_secs,
                    kind,
                    limit_percent,
                    ..
                } => {
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                    match rate_limit_status_text(*reset_at_epoch_secs, *kind, *limit_percent) {
                        Some(text) => {
                            tokio::fs::write(&status_file, text)
                                .await
                                .context("Failed to write status file")?;
                        }
                        None => tracing::warn!(
                            reset_at_epoch_secs,
                            "rate limit reset timestamp out of range; status unchanged"
                        ),
                    }
                }

                Message::LLMRateLimitResumed {} => {
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                    tokio::fs::write(&status_file, "Streaming...")
                        .await
                        .context("Failed to write status file")?;
                }

                _ => {
                    // All other events: write to main display only
                    append_event(&display_file, &event)
                        .await
                        .context("Failed to append display event")?;
                }
            }

            if should_update_session_meta(&event.msg) {
                let summary = conv_client.conversation_summary();
                update_session_meta_from_summary(&session_dir, &summary, session_mode)
                    .with_context(|| {
                        format!(
                            "Failed to update session metadata for {}",
                            session_dir.display()
                        )
                    })?;
            }
        }
        tracing::debug!("event_writer finished");
        Ok(())
    }) // Box::pin
}

struct ClientHandlerContext {
    conv_client: Arc<ConversationClient>,
    tool_clients: ToolClientMap,
    shutdown_tx: Arc<broadcast::Sender<()>>,
    manager: Arc<ConversationManager>,
    lease_tracker: Arc<ClientLeaseTracker>,
    owner_kind: RuntimeOwnerKind,
    session_mode: SessionMode,
    owner_shutdown_token: String,
    runtime_id: String,
    session_dir: PathBuf,
    token_limit: Option<auth::TokenLimit>,
    token_limit_file: PathBuf,
    token_limit_lock: Arc<tokio::sync::Mutex<()>>,
}

fn runtime_info(
    lease_tracker: &ClientLeaseTracker,
    owner_kind: RuntimeOwnerKind,
    session_mode: SessionMode,
    runtime_id: &str,
) -> SessionRuntimeInfo {
    let timeout = lease_tracker.timeout();
    SessionRuntimeInfo {
        active: true,
        owner_kind,
        session_mode,
        active_lease_count: lease_tracker.active_count(Instant::now()),
        lease_timeout_seconds: timeout.as_secs(),
        runtime_id: runtime_id.to_string(),
    }
}

pub(crate) fn validate_owner_shutdown_token(provided: &str, expected: &str) -> bool {
    let provided_digest = sha2::Sha256::digest(provided.as_bytes());
    let expected_digest = sha2::Sha256::digest(expected.as_bytes());
    let tokens_match: bool = provided_digest.ct_eq(&expected_digest).into();
    !provided.is_empty() && !expected.is_empty() && tokens_match
}

async fn handle_client(stream: UnixStream, context: ClientHandlerContext) {
    let shutdown_rx = context.shutdown_tx.subscribe();
    if let Err(e) = handle_client_inner(stream, context, shutdown_rx).await {
        eprintln!("[Server] Client handler error: {}", e);
    }
}

/// Dispatch the message to the appropriate conversation client, optionally
/// with pre-saved media filenames (from the session's `media/` directory).
async fn handle_send_message(
    content: &str,
    conversation_id: Option<&str>,
    conv_client: &Arc<ConversationClient>,
    manager: &Arc<ConversationManager>,
    media_filenames: Option<Vec<String>>,
) -> Result<()> {
    let client = resolve_client(conversation_id, conv_client, manager)?;
    match media_filenames {
        Some(filenames) if !filenames.is_empty() => {
            // Validate each filename to prevent path traversal
            for f in &filenames {
                llm_rs::media::validate_media_filename(f).context("Invalid media filename")?;
            }
            client.send_chat_with_media(content, filenames).await?;
        }
        _ => {
            client.send_chat(content).await?;
        }
    }
    Ok(())
}

/// Resolve the target conversation client: either a specific conversation by id,
/// or the default conversation client.
fn resolve_client(
    conversation_id: Option<&str>,
    conv_client: &Arc<ConversationClient>,
    manager: &Arc<ConversationManager>,
) -> Result<Arc<ConversationClient>> {
    match conversation_id {
        Some(conv_id) => manager
            .get_conversation(conv_id)
            .map_err(|e| anyhow::anyhow!("{}", e))?
            .ok_or_else(|| anyhow::anyhow!("Conversation '{}' not found", conv_id)),
        None => Ok(Arc::clone(conv_client)),
    }
}

/// Error text for a token limit command on a session that has no OAuth usage
/// source.
const TOKEN_LIMIT_UNSUPPORTED: &str =
    "token limit is only supported for claude-oauth and open-ai-oauth sessions";

/// Apply a token limit command: check the value, write the limit file, and
/// store the value in the shared handle. A rejected or failed command changes
/// nothing.
///
/// The lock keeps the file write and the handle update in one step, so two
/// concurrent commands cannot leave the file and the handle with different
/// values.
async fn apply_token_limit(
    token_limit: Option<&auth::TokenLimit>,
    limit_lock: &tokio::sync::Mutex<()>,
    limit_file: &Path,
    limit_percent: Option<u8>,
) -> Result<()> {
    let Some(token_limit) = token_limit else {
        anyhow::bail!(TOKEN_LIMIT_UNSUPPORTED);
    };
    if let Some(percent) = limit_percent
        && !(1..=100).contains(&percent)
    {
        anyhow::bail!("token limit must be between 1 and 100, got {percent}");
    }
    let _guard = limit_lock.lock().await;
    let text = token_limit_file_text(limit_percent);
    tokio::fs::write(limit_file, text)
        .await
        .with_context(|| format!("Failed to write token limit file {:?}", limit_file))?;
    token_limit.set(limit_percent);
    Ok(())
}

/// The text of `<session_dir>/token_limit.txt`: the decimal percentage, or an
/// empty file when no limit is set.
fn token_limit_file_text(limit_percent: Option<u8>) -> String {
    limit_percent
        .map(|percent| percent.to_string())
        .unwrap_or_default()
}

async fn handle_client_inner(
    stream: UnixStream,
    context: ClientHandlerContext,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> Result<()> {
    let ClientHandlerContext {
        conv_client,
        tool_clients,
        shutdown_tx,
        manager,
        lease_tracker,
        owner_kind,
        session_mode,
        owner_shutdown_token,
        runtime_id,
        session_dir,
        token_limit,
        token_limit_file,
        token_limit_lock,
    } = context;
    let framed = Framed::new(stream, LengthDelimitedCodec::new());
    let (mut sink, mut stream) = framed.split();

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.recv() => break,
            result = stream.next() => {
                let Some(Ok(bytes)) = result else { break };
                let Ok(msg) = serde_json::from_slice::<ClientMessage>(&bytes) else { continue };

                match msg {
                    ClientMessage::SendMessage { conversation_id, content, media_filenames } => {
                        let result = handle_send_message(
                            &content,
                            conversation_id.as_deref(),
                            &conv_client,
                            &manager,
                            media_filenames,
                        )
                        .await;
                        match result {
                            Ok(()) => send_msg(&mut sink, &ServerMessage::Ack).await?,
                            Err(e) => send_msg(&mut sink, &ServerMessage::Error {
                                message: format!("Chat error: {}", e),
                            }).await?,
                        }
                    }
                    ClientMessage::UserRequestEnd { conversation_id } => {
                        match manager.get_conversation(&conversation_id) {
                            Ok(Some(client)) => {
                                // Broadcast UserRequestEnd on the subagent's channel (for UI)
                                client
                                    .notify_msg(Message::UserRequestEnd {
                                        conversation_id: conversation_id.clone(),
                                    })
                                    .context("failed to broadcast UserRequestEnd")?;

                                // Resolve: extract response and send ToolCallResolved to parent
                                if let Some((parent_conv_id, tool_call_id)) = manager.get_subagent_parent(&conversation_id)
                                    && let Ok(Some(parent_client)) = manager.get_conversation(&parent_conv_id)
                                    && let Some(response) = client.extract_latest_response()
                                {
                                    let formatted = format_subagent_result(
                                        &conversation_id, &response, &MessageEndStatus::Succeeded,
                                    );
                                    parent_client.send_tool_call_resolved(
                                        tool_call_id, Arc::new(formatted),
                                    ).await
                                        .context("failed to send ToolCallResolved to parent")?;
                                }

                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Ok(None) => {
                                send_msg(&mut sink, &ServerMessage::Error {
                                    message: format!("Conversation '{}' not found", conversation_id),
                                }).await?;
                            }
                            Err(e) => {
                                send_msg(&mut sink, &ServerMessage::Error {
                                    message: format!("Error looking up conversation: {}", e),
                                }).await?;
                            }
                        }
                    }
                    ClientMessage::CancelTool { tool_call_id } => {
                        let client = tool_clients.lock().get(&tool_call_id).cloned();
                        if let Some(client) = client {
                            client.cancel_tool(&tool_call_id);
                            send_msg(&mut sink, &ServerMessage::Ack).await?;
                        } else {
                            send_msg(&mut sink, &ServerMessage::Error {
                                message: format!("Tool call '{}' not found", tool_call_id),
                            }).await?;
                        }
                    }
                    ClientMessage::CancelConversation { conversation_id } => {
                        match manager.get_conversation(&conversation_id) {
                            Ok(Some(client)) => {
                                client.cancel();
                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Ok(None) => {
                                send_msg(&mut sink, &ServerMessage::Error {
                                    message: format!("Conversation '{}' not found", conversation_id),
                                }).await?;
                            }
                            Err(e) => {
                                send_msg(&mut sink, &ServerMessage::Error {
                                    message: format!("Error looking up conversation: {}", e),
                                }).await?;
                            }
                        }
                    }
                    ClientMessage::ResolvePermission { key, decision, request_id } => {
                        match manager.permission_manager().resolve(&key, &decision, request_id.as_deref()) {
                            Ok(()) => {
                                if let Err(e) = conv_client.notify_msg(Message::PermissionUpdated {}) {
                                    tracing::error!(error = %e, "failed to broadcast PermissionUpdated");
                                }
                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Err(e) => send_msg(&mut sink, &ServerMessage::Error {
                                message: format!("Failed to resolve permission: {}", e),
                            }).await?,
                        }
                    }
                    ClientMessage::AddPermission { key, scope } => {
                        match manager.permission_manager().add_permission(key, scope) {
                            Ok(()) => {
                                if let Err(e) = conv_client.notify_msg(Message::PermissionUpdated {}) {
                                    tracing::error!(error = %e, "failed to broadcast PermissionUpdated");
                                }
                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Err(e) => send_msg(&mut sink, &ServerMessage::Error {
                                message: format!("Failed to add permission: {}", e),
                            }).await?,
                        }
                    }
                    ClientMessage::RevokePermission { key } => {
                        match manager.permission_manager().revoke(&key) {
                            Ok(()) => {
                                if let Err(e) = conv_client.notify_msg(Message::PermissionUpdated {}) {
                                    tracing::error!(error = %e, "failed to broadcast PermissionUpdated");
                                }
                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Err(e) => send_msg(&mut sink, &ServerMessage::Error {
                                message: format!("Failed to revoke permission: {}", e),
                            }).await?,
                        }
                    }
                    ClientMessage::GetPermissionState => {
                        let state = manager.permission_manager().snapshot();
                        send_msg(&mut sink, &ServerMessage::PermissionState(state)).await?;
                    }
                    ClientMessage::RegisterClientLease { client_kind, client_label } => {
                        let client_id = lease_tracker.register(client_kind, client_label, Instant::now());
                        let info = ClientLeaseInfo {
                            client_id,
                            lease_timeout_seconds: lease_tracker.timeout().as_secs(),
                            runtime_info: runtime_info(&lease_tracker, owner_kind, session_mode, &runtime_id),
                        };
                        send_msg(&mut sink, &ServerMessage::ClientLeaseRegistered(info)).await?;
                    }
                    ClientMessage::HeartbeatClientLease { client_id } => {
                        if lease_tracker.heartbeat(&client_id, Instant::now()) {
                            send_msg(
                                &mut sink,
                                &ServerMessage::SessionRuntimeInfo(runtime_info(
                                    &lease_tracker,
                                    owner_kind,
                                    session_mode,
                                    &runtime_id,
                                )),
                            )
                            .await?;
                        } else {
                            send_msg(&mut sink, &ServerMessage::Error {
                                message: format!("client lease '{}' not found", client_id),
                            }).await?;
                        }
                    }
                    ClientMessage::DetachClientLease { client_id } => {
                        lease_tracker.detach(&client_id);
                        send_msg(&mut sink, &ServerMessage::Ack).await?;
                    }
                    ClientMessage::GetSessionRuntimeInfo => {
                        send_msg(
                            &mut sink,
                            &ServerMessage::SessionRuntimeInfo(runtime_info(
                                &lease_tracker,
                                owner_kind,
                                session_mode,
                                &runtime_id,
                            )),
                        )
                        .await?;
                    }
                    ClientMessage::SetSessionName { name } => {
                        // The name text stays out of the log. Only its length is logged.
                        let name_chars = name.as_deref().map_or(0, |name| name.trim().chars().count());
                        match set_session_name(&session_dir, name.as_deref()) {
                            Ok(()) => {
                                tracing::info!(
                                    session_dir = ?session_dir,
                                    name_chars,
                                    "session name updated"
                                );
                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Err(e) => {
                                send_msg(&mut sink, &ServerMessage::Error {
                                    message: e.to_string(),
                                }).await?;
                            }
                        }
                    }
                    ClientMessage::SetTokenLimit { limit_percent } => {
                        match apply_token_limit(
                            token_limit.as_ref(),
                            &token_limit_lock,
                            &token_limit_file,
                            limit_percent,
                        )
                        .await
                        {
                            Ok(()) => {
                                tracing::info!(
                                    session_dir = ?session_dir,
                                    limit_percent = ?limit_percent,
                                    "session token limit updated"
                                );
                                send_msg(&mut sink, &ServerMessage::Ack).await?;
                            }
                            Err(e) => {
                                send_msg(&mut sink, &ServerMessage::Error {
                                    message: e.to_string(),
                                }).await?;
                            }
                        }
                    }
                    ClientMessage::AuthorizedShutdown { owner_token } => {
                        if !validate_owner_shutdown_token(&owner_token, &owner_shutdown_token) {
                            tracing::warn!("rejected shutdown request with invalid owner token");
                            send_msg(&mut sink, &ServerMessage::Error {
                                message: "invalid owner shutdown token".to_string(),
                            }).await?;
                            continue;
                        }
                        send_msg(&mut sink, &ServerMessage::Ack).await?;
                        if shutdown_tx.send(()).is_err() {
                            tracing::warn!("shutdown receiver already dropped");
                        }
                        return Ok(());
                    }
                }
            }
        }
    }

    Ok(())
}

async fn send_msg<S>(sink: &mut S, msg: &ServerMessage) -> Result<()>
where
    S: futures::Sink<Bytes, Error = std::io::Error> + Unpin,
{
    let json = serde_json::to_vec(msg)?;
    sink.send(Bytes::from(json)).await?;
    Ok(())
}

pub(crate) fn next_tool_display_preview_chunk(
    content_text: &str,
    display_preview_chars: usize,
    display_preview_finished: bool,
) -> (Option<String>, usize, bool) {
    if display_preview_finished || content_text.is_empty() {
        return (None, display_preview_chars, display_preview_finished);
    }

    let remaining = PREVIEW_MAX_CHARS.saturating_sub(display_preview_chars);
    if remaining == 0 {
        return (None, display_preview_chars, true);
    }

    let content_chars = content_text.chars().count();
    let preview: String = content_text.chars().take(remaining).collect();
    let new_preview_chars = display_preview_chars.saturating_add(preview.chars().count());
    let finished = content_chars >= remaining;

    if preview.is_empty() {
        (None, new_preview_chars, finished)
    } else {
        (Some(preview), new_preview_chars, finished)
    }
}

async fn append_display_preview_chunk(
    display_file: &PathBuf,
    id: UniqueId,
    tool_call_id: &str,
    tool_name: &str,
    content_text: &str,
    state: &mut ToolCallState,
) -> Result<()> {
    let (preview, display_preview_chars, display_preview_finished) =
        next_tool_display_preview_chunk(
            content_text,
            state.display_preview_chars,
            state.display_preview_finished,
        );
    state.display_preview_chars = display_preview_chars;
    state.display_preview_finished = display_preview_finished;

    let Some(preview) = preview else {
        return Ok(());
    };

    let preview_event = BroadcastMessage {
        id,
        msg: Message::ToolOutputChunk {
            tool_call_id: tool_call_id.to_string(),
            tool_name: tool_name.to_string(),
            content: Arc::new(llm_rs::media::ContentPart::Text(preview)),
        },
    };
    append_event(display_file, &preview_event).await
}

async fn append_event(file: &PathBuf, event: &BroadcastMessage) -> Result<()> {
    let mut line = serde_json::to_string(event)?;
    line.push('\n');

    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .await?;
    f.write_all(line.as_bytes()).await?;
    f.flush().await?;
    Ok(())
}

/// On resume, close any tool calls or subagents that were still "running"
/// when the previous session exited. Appends synthetic Cancelled end events
/// to display.jsonl files and updates status files.
///
/// Synthetic end events reserve their ids from each directory's resumed
/// conversation client (`clients` maps every dir to the client that owns its
/// id space: the root client plus every resumed subagent). Subagent dirs
/// whose conversation was NOT resumed (orphaned dirs, missing/corrupt state)
/// are never written again, so their synthetic ids come from a fresh local
/// generator (epoch 0, counter 0) — duplicate ids in an abandoned file are
/// harmless.
pub(crate) async fn close_stale_running_items(
    session_dir: &PathBuf,
    clients: &HashMap<PathBuf, &ConversationClient>,
) -> Result<()> {
    close_stale_in_dir(session_dir, clients).await
}

/// Minimal wire shape of a display.jsonl envelope, used only by the stale
/// scan in [`close_stale_in_dir`]. Only the six variants that can open or
/// close a tool call / subagent are deserialized; every other variant maps
/// to [`StaleScanMsg::Other`] without materializing its payload.
#[derive(serde::Deserialize)]
struct StaleScanEnvelope {
    msg: StaleScanMsg,
}

/// The stale-relevant subset of `Message`, matching the externally-tagged
/// wire format (`{"ToolMessageStart": {...}}`). `Other` catches every
/// remaining variant (thinking/chunk/arg-chunk events, ~97% of lines) so
/// the scan never needs the full `Message` type.
#[derive(serde::Deserialize)]
enum StaleScanMsg {
    ToolMessageStart {
        tool_call_id: String,
        tool_name: String,
    },
    ToolMessageEnd {
        tool_call_id: String,
    },
    SubAgentStart {
        conversation_id: String,
    },
    SubAgentTurnEnd {
        conversation_id: String,
    },
    SubAgentContinue {
        conversation_id: String,
    },
    SubAgentEnd {
        conversation_id: String,
    },
    #[serde(other)]
    Other,
}

/// Id source for a directory's synthetic stale-close events: either the
/// resumed conversation client that owns the dir's id space (mints
/// epoch-prefixed ids from its generator, non-broadcasting), or a fresh local
/// generator for an orphaned subagent dir that will never be written again.
enum StaleCloseIdSource<'a> {
    Client(&'a ConversationClient),
    Local(&'a UniqueIdGenerator),
}

impl StaleCloseIdSource<'_> {
    fn get_unique_id(&self) -> UniqueId {
        match self {
            StaleCloseIdSource::Client(client) => client.get_unique_id(),
            StaleCloseIdSource::Local(generator) => generator.get_unique_id(),
        }
    }
}

/// Process a single directory's display.jsonl, close stale items, and recurse
/// into subagent dirs. Synthetic end events for a resumed dir reserve ids
/// from that dir's conversation client (`clients`); orphaned subagent dirs
/// (no resumed conversation) use a fresh local generator (epoch 0).
fn close_stale_in_dir<'a>(
    dir: &'a PathBuf,
    clients: &'a HashMap<PathBuf, &'a ConversationClient>,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        let display_file = dir.join("display.jsonl");
        if !display_file.exists() {
            return Ok(());
        }

        let content = tokio::fs::read_to_string(&display_file)
            .await
            .with_context(|| format!("Failed to read {:?}", display_file))?;

        // Track open tool calls: tool_call_id -> tool_name
        let mut open_tools: HashMap<String, String> = HashMap::new();

        // Track subagent states: conversation_id -> is_running
        // true = Running (needs closing), false = Idle (already has turn end)
        let mut subagent_running: HashMap<String, bool> = HashMap::new();

        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            // Fast path: only the six stale-relevant variants can change the
            // open-tool / running-subagent state. Skip the ~97% of lines
            // that are chunk/thinking/arg-chunk events with a substring
            // check (no JSON parsing at all).
            if !crate::display_scan::line_mentions_any(
                line,
                crate::display_scan::STALE_CLOSE_MARKERS,
            ) {
                continue;
            }
            // Minimal typed parse of the stale-relevant subset: the envelope
            // format first, then the bare legacy Message format for old
            // sessions (whose unknown msg_id field serde drops). Unknown
            // variants (e.g. content that merely mentions a marker name)
            // deserialize to `Other` with no payload materialization.
            let msg: StaleScanMsg = match serde_json::from_str::<StaleScanEnvelope>(line) {
                Ok(envelope) => envelope.msg,
                Err(_) => match serde_json::from_str::<StaleScanMsg>(line) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::warn!(error = %e, "Skipping unparseable line in display.jsonl");
                        continue;
                    }
                },
            };
            match msg {
                StaleScanMsg::ToolMessageStart {
                    tool_call_id,
                    tool_name,
                } => {
                    open_tools.insert(tool_call_id, tool_name);
                }
                StaleScanMsg::ToolMessageEnd { tool_call_id } => {
                    open_tools.remove(&tool_call_id);
                }
                StaleScanMsg::SubAgentStart { conversation_id } => {
                    subagent_running.insert(conversation_id, true);
                }
                StaleScanMsg::SubAgentTurnEnd { conversation_id } => {
                    if let Some(running) = subagent_running.get_mut(&conversation_id) {
                        *running = false;
                    }
                }
                StaleScanMsg::SubAgentContinue { conversation_id } => {
                    if let Some(running) = subagent_running.get_mut(&conversation_id) {
                        *running = true;
                    }
                }
                StaleScanMsg::SubAgentEnd { conversation_id } => {
                    subagent_running.remove(&conversation_id);
                }
                StaleScanMsg::Other => {}
            }
        }

        // Id source for the synthetic end events below: the dir's resumed
        // conversation client mints ids from its epoch-prefixed generator
        // (non-broadcasting — using notify_msg here would push the synthetic
        // events into msgs history and re-broadcast them into the resume
        // event writers' subscribe stream, re-appending duplicates to
        // display.jsonl). An orphaned subagent dir (no resumed conversation,
        // e.g. missing/corrupt state) is never written again, so a fresh
        // local generator (epoch 0, counter 0) suffices: duplicate ids in an
        // abandoned file are harmless, and no future broadcast targets it.
        // `UniqueIdGenerator::new(None)` never fails (no state dir, no epoch
        // file protocol).
        let local_generator;
        let id_source: StaleCloseIdSource<'_> = match clients.get(dir) {
            Some(client) => StaleCloseIdSource::Client(client),
            None => {
                local_generator = UniqueIdGenerator::new(None)?;
                StaleCloseIdSource::Local(&local_generator)
            }
        };

        // Close stale tool calls
        for tool_call_id in open_tools.keys() {
            tracing::info!(tool_call_id, dir = ?dir, "Closing stale running tool call");

            let end_event = BroadcastMessage {
                id: id_source.get_unique_id(),
                msg: Message::ToolMessageEnd {
                    tool_call_id: tool_call_id.clone(),
                    end_status: MessageEndStatus::Cancelled,
                    input_tokens: 0,
                    output_tokens: 0,
                },
            };

            append_event(&display_file, &end_event)
                .await
                .with_context(|| {
                    format!(
                        "Failed to append synthetic ToolMessageEnd for {}",
                        tool_call_id
                    )
                })?;

            // Also append to per-tool-call file
            let tc_file = dir.join(format!("tool-call-{}.jsonl", tool_call_id));
            if tc_file.exists() {
                append_event(&tc_file, &end_event).await.with_context(|| {
                    format!("Failed to append synthetic ToolMessageEnd to {:?}", tc_file)
                })?;
            }

            // Update status file
            let tc_status = dir.join(format!("tool-call-{}-status.txt", tool_call_id));
            tokio::fs::write(&tc_status, "Cancelled")
                .await
                .with_context(|| format!("Failed to write tool call status {:?}", tc_status))?;
        }

        // Close stale running subagents (only those still in Running state)
        for (conversation_id, is_running) in &subagent_running {
            if !*is_running {
                continue;
            }

            tracing::info!(conversation_id, dir = ?dir, "Closing stale running subagent");

            let end_event = BroadcastMessage {
                id: id_source.get_unique_id(),
                msg: Message::SubAgentTurnEnd {
                    conversation_id: conversation_id.clone(),
                    end_status: MessageEndStatus::Cancelled,
                    response: Arc::new(String::new()),
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                },
            };

            append_event(&display_file, &end_event)
                .await
                .with_context(|| {
                    format!(
                        "Failed to append synthetic SubAgentTurnEnd for {}",
                        conversation_id
                    )
                })?;

            // Update subagent status file
            let sa_status = dir
                .join(format!("subagent-{}", conversation_id))
                .join("status.txt");
            if sa_status.exists() {
                tokio::fs::write(&sa_status, "Cancelled")
                    .await
                    .with_context(|| format!("Failed to write subagent status {:?}", sa_status))?;
            }
        }

        // Recurse into subagent directories
        let mut read_dir = tokio::fs::read_dir(dir)
            .await
            .with_context(|| format!("Failed to read directory {:?}", dir))?;
        while let Some(entry) = read_dir.next_entry().await? {
            let name = entry.file_name();
            let name_str = match tcode_encoding::path_to_str(Path::new(&name)) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        path = ?entry.path(),
                        "Skipping entry with non-UTF-8 name during stale subagent scan"
                    );
                    continue;
                }
            };
            if name_str.starts_with("subagent-") && entry.file_type().await?.is_dir() {
                let subdir = entry.path();
                close_stale_in_dir(&subdir, clients)
                    .await
                    .with_context(|| format!("Failed to close stale items in {:?}", subdir))?;
            }
        }

        Ok(())
    }) // Box::pin
}
