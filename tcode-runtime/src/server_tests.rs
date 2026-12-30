use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use llm_rs::conversation::{
    BroadcastMessage, ConversationClient, ConversationManager, ConversationOptions,
    ConversationState, Message, MessageEndStatus, RateLimitKind,
};
use llm_rs::llm::{ChatOptions, LLM, LLMEvent, LLMMessage, ModelInfo};
use llm_rs::media::{ContentPart, MediaData};
use llm_rs::permission::{
    KEY_HOSTNAME, KEY_PATH, PermissionKey, PermissionManager, PermissionScope, PermissionState,
    SCOPE_FILE_READ, SCOPE_FILE_WRITE, SCOPE_WEB_FETCH, WILDCARD_VALUE,
};
use llm_rs::tool::{ContainerConfig, Tool, normalize_schema};
use tokio::net::UnixListener;
use tokio_stream::Stream;

use crate::bootstrap::send_socket_message;
use crate::project::{project_config_dir, project_sessions_dir};
use crate::protocol::{
    ClientKind, ClientMessage, RuntimeOwnerKind, ServerMessage, SessionRuntimeInfo,
};
use crate::server::{
    ClientLeaseTracker, EventWriterActivityGuard, Server, ServerRuntimeOptions,
    WebIdleShutdownPolicy, WorkActivityTracker, assistant_activity_key, close_stale_running_items,
    next_tool_display_preview_chunk, run_event_writer, tool_activity_key,
    validate_owner_shutdown_token,
};
use crate::session::{SessionMeta, SessionMode, read_session_meta, register_live_link_at};
use crate::test_support::{HomeGuard, TestDir};

/// Create a conversation client whose generator owns `dir`'s id space. A new
/// conversation runs the epoch-file protocol: read `msg-id-epoch` (missing ->
/// 0), bump it by one, and start the counter at 0 — before any id is minted.
async fn test_conversation_client(dir: &Path) -> anyhow::Result<Arc<ConversationClient>> {
    let permissions_file = dir.join("permissions.json");
    tokio::fs::write(&permissions_file, "[]").await?;
    let manager = ConversationManager::new(permissions_file, None);
    let (_conv_id, client) = manager.new_conversation_with_id(
        "test-conv".to_string(),
        Box::new(MockLlm::default()),
        "test-model",
        vec![],
        ChatOptions::default(),
        ConversationOptions {
            max_subagent_depth: 10,
            state_dir: Some(dir.to_path_buf()),
            supports_media: false,
            web_fetch_budget: None,
            subagent_depth: 0,
            single_turn: true,
        },
    )?;
    Ok(client)
}

type RegisteredTools = Vec<Arc<Tool>>;

#[derive(Clone, Default)]
struct MockLlm {
    registrations: Arc<parking_lot::Mutex<Vec<RegisteredTools>>>,
    supports_image_generation: bool,
}

impl LLM for MockLlm {
    fn register_tools(&mut self, tools: Vec<Arc<Tool>>) {
        self.registrations.lock().push(tools);
    }

    fn supports_image_generation(&self) -> bool {
        self.supports_image_generation
    }

    fn chat(
        &self,
        _model: &str,
        _msgs: &[LLMMessage],
        _options: &ChatOptions,
    ) -> Pin<Box<dyn Stream<Item = LLMEvent> + Send>> {
        Box::pin(tokio_stream::empty())
    }

    fn clone_box(&self) -> Box<dyn LLM> {
        Box::new(self.clone())
    }

    fn set_media_dir(&mut self, _dir: Option<PathBuf>) {}

    fn available_models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }
}

fn test_server(socket_path: PathBuf, session_dir: PathBuf, owner_token: &str) -> Server {
    test_server_with_owner(
        socket_path,
        session_dir,
        owner_token,
        RuntimeOwnerKind::Serve,
    )
}

fn test_server_with_owner(
    socket_path: PathBuf,
    session_dir: PathBuf,
    owner_token: &str,
    owner_kind: RuntimeOwnerKind,
) -> Server {
    test_server_with_token_limit(socket_path, session_dir, owner_token, owner_kind, None)
}

fn test_server_with_token_limit(
    socket_path: PathBuf,
    session_dir: PathBuf,
    owner_token: &str,
    owner_kind: RuntimeOwnerKind,
    token_limit: Option<auth::TokenLimit>,
) -> Server {
    Server::new_with_runtime_options(
        socket_path,
        session_dir.join("display.jsonl"),
        session_dir.join("status.txt"),
        session_dir.join("usage.txt"),
        session_dir.join("effort.txt"),
        session_dir.clone(),
        session_dir.join("conversation.json"),
        Box::new(MockLlm::default()),
        "mock-model".to_string(),
        ChatOptions::default(),
        10,
        false,
        None,
        token_limit,
        None,
        ServerRuntimeOptions {
            owner_kind,
            session_mode: SessionMode::Normal,
            owner_shutdown_token: owner_token.to_string(),
            lease_timeout: Duration::from_secs(60),
        },
        false,
    )
}

#[tokio::test]
async fn failed_runtime_start_keeps_the_previous_live_link() -> anyhow::Result<()> {
    let dir = TestDir::new("server_tests");
    let _home_guard = HomeGuard::set(dir.path());
    let session_dir = dir.path().join(".tcode/sessions/abc123xy");
    let live_dir = dir.path().join(".tcode/live");
    let socket_path = session_dir.join("server.sock");
    std::fs::create_dir_all(&socket_path)?;
    register_live_link_at(&live_dir, &session_dir)?;
    let link = live_dir.join("abc123xy");
    let previous_modified = std::fs::symlink_metadata(&link)?.modified()?;

    for owner_kind in [
        RuntimeOwnerKind::Cli,
        RuntimeOwnerKind::Web,
        RuntimeOwnerKind::Serve,
    ] {
        let server = test_server_with_owner(
            socket_path.clone(),
            session_dir.clone(),
            "owner-token",
            owner_kind,
        );
        assert!(server.run(None).await.is_err());
        assert_eq!(std::fs::read_link(&link)?, session_dir);
        assert_eq!(
            std::fs::symlink_metadata(&link)?.modified()?,
            previous_modified
        );
        assert!(socket_path.is_dir());
    }
    Ok(())
}

async fn runtime_snapshots(
    server: Server,
    socket_path: PathBuf,
    owner_token: &str,
) -> anyhow::Result<(SessionRuntimeInfo, PermissionState)> {
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(server.run(Some(ready_tx)));
    let ready_result: anyhow::Result<()> = async {
        ready_rx.await??;
        Ok(())
    }
    .await;
    if let Err(error) = ready_result {
        handle.await??;
        return Err(error);
    }

    let snapshots = async {
        let response =
            send_socket_message(socket_path.clone(), &ClientMessage::GetSessionRuntimeInfo).await?;
        let Some(ServerMessage::SessionRuntimeInfo(info)) = response else {
            anyhow::bail!("expected runtime info response");
        };
        let response =
            send_socket_message(socket_path.clone(), &ClientMessage::GetPermissionState).await?;
        let Some(ServerMessage::PermissionState(state)) = response else {
            anyhow::bail!("expected permission state response");
        };
        Ok((info, state))
    }
    .await;

    let shutdown_response = send_socket_message(
        socket_path,
        &ClientMessage::AuthorizedShutdown {
            owner_token: owner_token.to_string(),
        },
    )
    .await;
    if !matches!(shutdown_response, Ok(Some(ServerMessage::Ack))) {
        handle.abort();
        match handle.await {
            Ok(result) => result?,
            Err(error) if error.is_cancelled() => {}
            Err(error) => return Err(error.into()),
        }
        anyhow::bail!("expected shutdown acknowledgment, got {shutdown_response:?}");
    }
    handle.await??;
    snapshots
}

/// Start a runtime server and wait until it accepts messages.
async fn start_test_runtime(
    socket_path: &Path,
    session_dir: &Path,
    owner_token: &str,
) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let server = test_server(
        socket_path.to_path_buf(),
        session_dir.to_path_buf(),
        owner_token,
    );
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(server.run(Some(ready_tx)));
    ready_rx.await??;
    Ok(handle)
}

/// Start a runtime server with a token limit handle and wait until it accepts
/// messages.
async fn start_test_runtime_with_limit(
    socket_path: &Path,
    session_dir: &Path,
    owner_token: &str,
    token_limit: Option<auth::TokenLimit>,
) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
    let server = test_server_with_token_limit(
        socket_path.to_path_buf(),
        session_dir.to_path_buf(),
        owner_token,
        RuntimeOwnerKind::Serve,
        token_limit,
    );
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(server.run(Some(ready_tx)));
    ready_rx.await??;
    Ok(handle)
}

/// Shut the runtime server down through its owner token.
async fn shutdown_test_runtime(
    socket_path: PathBuf,
    owner_token: &str,
    handle: tokio::task::JoinHandle<anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let response = send_socket_message(
        socket_path,
        &ClientMessage::AuthorizedShutdown {
            owner_token: owner_token.to_string(),
        },
    )
    .await?;
    assert!(matches!(response, Some(ServerMessage::Ack)));
    handle.await??;
    Ok(())
}

fn file_permission_key(scope: &str, path: &Path) -> anyhow::Result<PermissionKey> {
    Ok(PermissionKey {
        tool: scope.to_string(),
        key: KEY_PATH.to_string(),
        value: tcode_encoding::path_to_str(&std::fs::canonicalize(path)?)?.to_string(),
    })
}

fn assert_session_root_read_default(
    state: &PermissionState,
    session_dir: &Path,
) -> anyhow::Result<()> {
    let root_key = file_permission_key(SCOPE_FILE_READ, session_dir)?;
    let root = Path::new(&root_key.value);
    let subtree_grants: Vec<_> = state
        .session
        .iter()
        .filter(|key| key.key == KEY_PATH && Path::new(&key.value).starts_with(root))
        .collect();
    assert_eq!(
        subtree_grants,
        vec![&root_key],
        "the session subtree must have only its root read default"
    );
    assert!(!state.project.contains(&root_key));
    assert!(state.pending.is_empty());
    assert!(session_dir.join("tool-logs").is_dir());
    if Path::new("/dev/null").exists() {
        for scope in [SCOPE_FILE_READ, SCOPE_FILE_WRITE] {
            assert!(
                state
                    .session
                    .contains(&file_permission_key(scope, Path::new("/dev/null"))?),
                "missing session-scoped {scope} default for /dev/null"
            );
        }
    }
    Ok(())
}

fn write_runtime_resume_state(
    state_path: &Path,
    id: &str,
    subagent_depth: usize,
) -> anyhow::Result<()> {
    let state = ConversationState {
        id: id.to_string(),
        model: "mock-model".to_string(),
        llm_msgs: vec![
            LLMMessage::System(format!("Original system prompt for {id}.")),
            LLMMessage::User(vec![ContentPart::Text("Describe the image.".to_string())]),
            LLMMessage::Assistant {
                content: "The image shows a tree.".to_string(),
                tool_calls: vec![],
                raw: None,
            },
        ],
        chat_options: ChatOptions::default(),
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cache_creation_tokens: 0,
        total_cache_read_tokens: 0,
        aggregate_input_tokens: 0,
        aggregate_output_tokens: 0,
        aggregate_cache_creation_tokens: 0,
        aggregate_cache_read_tokens: 0,
        single_turn: subagent_depth > 0,
        subagent_depth,
        web_fetch_budget_id: None,
    };
    std::fs::write(state_path, serde_json::to_string_pretty(&state)?)?;
    Ok(())
}

#[test]
fn client_lease_register_heartbeat_detach_and_prune() {
    let tracker = ClientLeaseTracker::new(Duration::from_secs(60));
    let now = Instant::now();

    let cli_id = tracker.register(ClientKind::Cli, Some("attach".to_string()), now);
    let web_id = tracker.register(ClientKind::Web, None, now);

    assert_eq!(tracker.active_count(now), 2);
    let snapshot = tracker.snapshot();
    assert_eq!(snapshot.len(), 2);
    assert!(snapshot.iter().any(|record| {
        record.client_kind == ClientKind::Cli && record.client_label.as_deref() == Some("attach")
    }));
    assert!(
        snapshot.iter().any(|record| {
            record.client_kind == ClientKind::Web && record.client_label.is_none()
        })
    );

    let renewed_at = now + Duration::from_secs(30);
    assert!(tracker.heartbeat(&cli_id, renewed_at));
    assert!(!tracker.heartbeat("missing-client", renewed_at));

    let prune_at = now + Duration::from_secs(61);
    assert!(!tracker.heartbeat(&web_id, prune_at));
    assert_eq!(tracker.active_count(prune_at), 1);

    assert!(tracker.detach(&cli_id));
    assert!(!tracker.detach(&cli_id));
    assert_eq!(tracker.active_count(prune_at), 0);
    assert!(!tracker.detach(&web_id));
}

#[test]
fn tool_display_preview_streams_until_char_cap() {
    let first_input = "a".repeat(150);
    let first_expected = "a".repeat(150);
    let (chunk, chars, finished) = next_tool_display_preview_chunk(&first_input, 0, false);
    assert_eq!(chunk.as_deref(), Some(first_expected.as_str()));
    assert_eq!(chars, 150);
    assert!(!finished);

    let second_input = "b".repeat(100);
    let second_expected = "b".repeat(50);
    let (chunk, chars, finished) = next_tool_display_preview_chunk(&second_input, chars, finished);
    assert_eq!(chunk.as_deref(), Some(second_expected.as_str()));
    assert_eq!(chars, 200);
    assert!(finished);

    let (chunk, chars, finished) = next_tool_display_preview_chunk("c", chars, finished);
    assert!(chunk.is_none());
    assert_eq!(chars, 200);
    assert!(finished);
}

#[test]
fn tool_display_preview_exact_cap_stops_future_chunks() {
    let input = "x".repeat(200);
    let expected = "x".repeat(200);
    let (chunk, chars, finished) = next_tool_display_preview_chunk(&input, 0, false);
    assert_eq!(chunk.as_deref(), Some(expected.as_str()));
    assert_eq!(chars, 200);
    assert!(finished);

    let (chunk, chars, finished) = next_tool_display_preview_chunk("y", chars, finished);
    assert!(chunk.is_none());
    assert_eq!(chars, 200);
    assert!(finished);
}

#[test]
fn work_activity_tracker_tracks_assistant_lifecycle() {
    let tracker = WorkActivityTracker::new();
    assert!(!tracker.has_active_work());

    tracker.assistant_started("conversation-1");
    assert!(tracker.has_active_work());

    tracker.assistant_finished("conversation-1");
    assert!(!tracker.has_active_work());
}

#[test]
fn work_activity_tracker_tracks_tool_lifecycle_and_duplicate_start() {
    let tracker = WorkActivityTracker::new();

    tracker.tool_started("tool-1");
    assert!(tracker.has_active_work());

    tracker.tool_started("tool-1");
    tracker.tool_finished("tool-1");
    assert!(!tracker.has_active_work());
}

#[test]
fn work_activity_tracker_tracks_subagent_turns_and_continuation() {
    let tracker = WorkActivityTracker::new();

    tracker.subagent_started("subagent-1");
    assert!(tracker.has_active_work());

    tracker.subagent_finished_or_idle("subagent-1");
    assert!(!tracker.has_active_work());

    tracker.subagent_started("subagent-1");
    assert!(tracker.has_active_work());

    tracker.subagent_finished_or_idle("subagent-1");
    assert!(!tracker.has_active_work());
}

#[test]
fn work_activity_tracker_requires_all_simultaneous_work_to_finish() {
    let tracker = WorkActivityTracker::new();

    tracker.assistant_started("conversation-1");
    tracker.tool_started("tool-1");
    tracker.subagent_started("subagent-1");
    assert!(tracker.has_active_work());

    tracker.assistant_finished("conversation-1");
    assert!(tracker.has_active_work());

    tracker.tool_finished("tool-1");
    assert!(tracker.has_active_work());

    tracker.subagent_finished_or_idle("subagent-1");
    assert!(!tracker.has_active_work());
}

#[test]
fn event_writer_activity_guard_cleans_unfinished_work_on_drop() {
    let tracker = Arc::new(WorkActivityTracker::new());

    {
        let mut guard = EventWriterActivityGuard::new(Arc::clone(&tracker));
        guard.assistant_started("conversation-1");
        guard.tool_started("tool-1");
        guard.subagent_started("subagent-1");
        assert!(tracker.has_active_work());
    }

    assert!(!tracker.has_active_work());
}

#[test]
fn event_writer_activity_guard_keeps_work_finished_before_drop_inactive() {
    let tracker = Arc::new(WorkActivityTracker::new());

    {
        let mut guard = EventWriterActivityGuard::new(Arc::clone(&tracker));
        guard.assistant_started("conversation-1");
        guard.tool_started("tool-1");
        guard.subagent_started("subagent-1");
        guard.assistant_finished("conversation-1");
        guard.tool_finished("tool-1");
        guard.subagent_finished_or_idle("subagent-1");
        assert!(!tracker.has_active_work());
    }

    assert!(!tracker.has_active_work());
}

#[tokio::test]
async fn event_writer_clears_media_status_for_session_project_and_failed_outputs()
-> anyhow::Result<()> {
    use futures::StreamExt;

    let media = MediaData::new("image.png".to_string(), "image/png".to_string());
    for (end_status, media, project_path) in [
        (MessageEndStatus::Succeeded, Some(media), None),
        (
            MessageEndStatus::Succeeded,
            None,
            Some("/project/image.png".to_string()),
        ),
        (MessageEndStatus::Failed, None, None),
    ] {
        let dir = TestDir::new("server_tests");
        let client = test_conversation_client(dir.path()).await?;
        let status = dir.join("status.txt");
        let pending_status = status.clone();
        let events = client.subscribe_new().take(2).inspect(move |event| {
            if let Ok(event) = event
                && matches!(event.msg, Message::AssistantMediaOutput { .. })
            {
                assert_eq!(
                    std::fs::read_to_string(&pending_status).as_deref().ok(),
                    Some("Generating media...")
                );
            }
        });
        client.notify_msg(Message::AssistantMediaGenerating {
            media_id: "image".to_string(),
        })?;
        client.notify_msg(Message::AssistantMediaOutput {
            media_id: "image".to_string(),
            end_status,
            media,
            project_path,
        })?;
        run_event_writer(
            Box::pin(events),
            dir.join("display.jsonl"),
            status.clone(),
            dir.join("token_usage.txt"),
            dir.path().to_path_buf(),
            SessionMode::Normal,
            None,
            client,
            Default::default(),
            Arc::new(WorkActivityTracker::new()),
        )
        .await?;
        assert_eq!(std::fs::read_to_string(status)?, "Streaming...");
    }
    Ok(())
}

#[test]
fn event_writer_assistant_activity_key_is_stable_across_message_events() {
    let tracker = Arc::new(WorkActivityTracker::new());
    let dir = TestDir::new("r");

    let mut guard = EventWriterActivityGuard::new(Arc::clone(&tracker));
    guard.assistant_started(assistant_activity_key(dir.path()));
    assert!(tracker.has_active_work());

    guard.assistant_finished(&assistant_activity_key(dir.path()));
    assert!(!tracker.has_active_work());
}

#[test]
fn event_writer_tool_activity_keys_are_namespaced_by_session_dir() {
    let tracker = Arc::new(WorkActivityTracker::new());
    let root_dir = TestDir::new("r");
    let nested_dir = root_dir.path().join("subagent-child");

    let mut root_guard = EventWriterActivityGuard::new(Arc::clone(&tracker));
    let mut nested_guard = EventWriterActivityGuard::new(Arc::clone(&tracker));

    root_guard.tool_started(tool_activity_key(root_dir.path(), "tool-1"));
    nested_guard.tool_started(tool_activity_key(&nested_dir, "tool-1"));
    assert!(tracker.has_active_work());

    root_guard.tool_finished(&tool_activity_key(root_dir.path(), "tool-1"));
    assert!(tracker.has_active_work());

    nested_guard.tool_finished(&tool_activity_key(&nested_dir, "tool-1"));
    assert!(!tracker.has_active_work());
}
#[test]
fn web_idle_shutdown_policy_active_lease_never_shuts_down() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(1, false, false, now));
    assert!(!policy.should_shutdown_after_prune(1, true, false, now + Duration::from_secs(120)));
}

#[test]
fn web_idle_shutdown_policy_zero_leases_no_work_uses_grace() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(0, false, false, now));
    assert!(!policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(59)));
    assert!(policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(60)));
}

#[test]
fn web_idle_shutdown_policy_resets_grace_when_lease_becomes_active() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(0, false, false, now));
    assert!(!policy.should_shutdown_after_prune(1, false, false, now + Duration::from_secs(30)));
    assert!(!policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(61)));
    assert!(policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(121)));
}

#[test]
fn web_idle_shutdown_policy_last_lease_expiry_no_work_shuts_down_immediately() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(1, false, false, now));
    assert!(policy.should_shutdown_after_prune(0, true, false, now + Duration::from_secs(60)));
}

#[test]
fn web_idle_shutdown_policy_last_lease_expiry_with_work_waits_until_inactive() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(1, false, false, now));
    assert!(!policy.should_shutdown_after_prune(0, true, true, now + Duration::from_secs(60)));
    assert!(!policy.should_shutdown_after_prune(0, false, true, now + Duration::from_secs(120)));
    assert!(policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(121)));
}

#[test]
fn web_idle_shutdown_policy_explicit_empty_with_work_does_not_advance_grace() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(0, false, true, now));
    assert!(!policy.should_shutdown_after_prune(0, false, true, now + Duration::from_secs(120)));
    assert!(!policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(121)));
    assert!(!policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(180)));
    assert!(policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(181)));
}

#[test]
fn web_idle_shutdown_policy_work_resets_existing_explicit_empty_grace() {
    let mut policy = WebIdleShutdownPolicy::new(Duration::from_secs(60));
    let now = Instant::now();

    assert!(!policy.should_shutdown_after_prune(0, false, false, now));
    assert!(!policy.should_shutdown_after_prune(0, false, true, now + Duration::from_secs(30)));
    assert!(!policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(120)));
    assert!(policy.should_shutdown_after_prune(0, false, false, now + Duration::from_secs(180)));
}

#[test]
fn shutdown_authorization_requires_owner_token_match() {
    assert!(validate_owner_shutdown_token("owner-token", "owner-token"));
    assert!(!validate_owner_shutdown_token(
        "attached-client",
        "owner-token"
    ));
    assert!(!validate_owner_shutdown_token("", "owner-token"));
    assert!(!validate_owner_shutdown_token("owner-token", ""));
}

#[test]
fn server_runtime_options_default_to_normal_session_mode() {
    assert_eq!(
        ServerRuntimeOptions::default().session_mode,
        SessionMode::Normal
    );
}

fn tool_names(tools: &[Arc<Tool>]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

#[tokio::test]
async fn web_only_runtime_reports_mode_and_registers_only_web_tools() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let llm = MockLlm::default();
    let server = Server::new_with_runtime_options(
        socket_path.clone(),
        dir.path().join("display.jsonl"),
        dir.path().join("status.txt"),
        dir.path().join("usage.txt"),
        dir.path().join("effort.txt"),
        dir.path().to_path_buf(),
        dir.path().join("conversation.json"),
        Box::new(llm.clone()),
        "mock-model".to_string(),
        ChatOptions::default(),
        10,
        false,
        None,
        None,
        None,
        ServerRuntimeOptions {
            owner_kind: RuntimeOwnerKind::Serve,
            session_mode: SessionMode::WebOnly,
            owner_shutdown_token: owner_token.to_string(),
            lease_timeout: Duration::from_secs(60),
        },
        false,
    );
    let (info, state) = runtime_snapshots(server, socket_path, owner_token).await?;
    assert!(info.active);
    assert_eq!(info.session_mode, SessionMode::WebOnly);
    assert_eq!(
        tool_names(&llm.registrations.lock()[0]),
        [
            "current_time",
            "web_fetch",
            "web_search",
            "subagent",
            "continue_subagent"
        ]
    );
    assert!(!dir.path().join("lsp-hint.txt").exists());

    assert_session_root_read_default(&state, dir.path())?;
    assert!(state.project.is_empty());
    assert!(!state.session.contains(&file_permission_key(
        SCOPE_FILE_READ,
        &std::env::current_dir()?,
    )?));
    let web_fetch_wildcard = PermissionKey {
        tool: SCOPE_WEB_FETCH.to_string(),
        key: KEY_HOSTNAME.to_string(),
        value: WILDCARD_VALUE.to_string(),
    };
    assert!(
        state.session.contains(&web_fetch_wildcard),
        "web-only session must auto-grant web_fetch > hostname > *"
    );
    Ok(())
}

fn test_container() -> ContainerConfig {
    ContainerConfig {
        name: "test-container".to_string(),
        runtime: "docker".to_string(),
        uid: 1000,
        gid: 1000,
        home: "/home/test".to_string(),
    }
}

async fn image_tool_registrations(
    session_mode: SessionMode,
    container_config: Option<ContainerConfig>,
    supports_image_generation: bool,
) -> anyhow::Result<Vec<RegisteredTools>> {
    let llm = MockLlm {
        supports_image_generation,
        ..MockLlm::default()
    };
    for resuming in [false, true] {
        let dir = TestDir::new("r");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home)?;
        let _home_guard = HomeGuard::set(&home);
        let session_dir = dir.path().join("abc123xy");
        std::fs::create_dir_all(&session_dir)?;
        let state_file = session_dir.join("conversation-state.json");
        let mut saved_states = Vec::new();
        if resuming {
            let child = session_dir.join("subagent-A");
            std::fs::create_dir_all(&child)?;
            for (path, id, depth) in [
                (state_file.clone(), "root", 0),
                (child.join("conversation-state.json"), "A", 1),
            ] {
                write_runtime_resume_state(&path, id, depth)?;
                let original = std::fs::read_to_string(&path)?;
                saved_states.push((path, original));
            }
        }
        let socket_path = dir.path().join("s");
        let owner_token = "owner-token";
        let server = Server::new_with_runtime_options(
            socket_path.clone(),
            session_dir.join("display.jsonl"),
            session_dir.join("status.txt"),
            session_dir.join("usage.txt"),
            session_dir.join("effort.txt"),
            session_dir,
            state_file,
            Box::new(llm.clone()),
            "mock-model".to_string(),
            ChatOptions::default(),
            10,
            false,
            None,
            None,
            container_config.clone(),
            ServerRuntimeOptions {
                owner_kind: RuntimeOwnerKind::Serve,
                session_mode,
                owner_shutdown_token: owner_token.to_string(),
                lease_timeout: Duration::from_secs(60),
            },
            false,
        );
        let (info, _) = runtime_snapshots(server, socket_path, owner_token).await?;
        assert_eq!(info.session_mode, session_mode);
        assert_eq!(llm.registrations.lock().len(), if resuming { 3 } else { 1 });
        for (path, original) in saved_states {
            assert_eq!(std::fs::read_to_string(&path)?, original, "{path:?}");
        }
    }
    Ok(std::mem::take(&mut *llm.registrations.lock()))
}

#[tokio::test]
async fn web_only_runtime_registers_generate_image_when_supported() -> anyhow::Result<()> {
    let registrations =
        image_tool_registrations(SessionMode::WebOnly, Some(test_container()), true).await?;
    for tools in registrations {
        assert_eq!(
            tool_names(&tools),
            [
                "current_time",
                "web_fetch",
                "web_search",
                "subagent",
                "continue_subagent",
                "generate_image"
            ]
        );
        let image = tools.last().expect("the last tool is generate_image");
        assert!(
            !normalize_schema(&image.param_schema)
                .to_string()
                .contains("output_path")
        );
        assert!(!image.description.contains("output_path"));
    }
    Ok(())
}

#[tokio::test]
async fn normal_runtime_registers_generate_image_when_supported() -> anyhow::Result<()> {
    for container in [None, Some(test_container())] {
        let in_container = container.is_some();
        let registrations = image_tool_registrations(SessionMode::Normal, container, true).await?;
        for tools in registrations {
            let image = tools
                .iter()
                .find(|tool| tool.name == "generate_image")
                .ok_or_else(|| anyhow::anyhow!("missing generate_image"))?;
            let schema = normalize_schema(&image.param_schema);
            let path = &schema["properties"]["output_path"];
            assert_eq!(path["type"], "string");
            assert!(path["description"].is_string());
            assert!(
                !schema["required"]
                    .as_array()
                    .is_some_and(|fields| fields.iter().any(|field| field == "output_path"))
            );
            assert!(image.description.contains("output_path"));
            assert_eq!(
                image
                    .description
                    .contains(tools::image_gen::CONTAINER_IMAGE_GUIDANCE),
                in_container
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn container_runtime_omits_generate_image_when_unsupported() -> anyhow::Result<()> {
    let registrations =
        image_tool_registrations(SessionMode::Normal, Some(test_container()), false).await?;
    for tools in registrations {
        assert!(!tool_names(&tools).contains(&"generate_image"));
    }
    Ok(())
}

async fn assert_normal_runtime_permission_defaults(resuming: bool) -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let cwd = std::env::current_dir()?;
    let cwd_key = file_permission_key(SCOPE_FILE_READ, &cwd)?;
    assert_ne!(cwd_key, file_permission_key(SCOPE_FILE_READ, &session_dir)?);

    let approved_file = session_dir.join("approved-history.json");
    std::fs::write(&approved_file, "{}")?;
    let project_grant = file_permission_key(SCOPE_FILE_READ, &approved_file)?;
    let permissions_path = project_config_dir(&cwd)?.join("permissions.json");
    PermissionManager::new(permissions_path.clone())
        .add_permission(project_grant.clone(), PermissionScope::Project)?;
    let persisted_permissions = std::fs::read(&permissions_path)?;

    let child_dir = session_dir.join("subagent-A");
    let nested_dir = child_dir.join("subagent-B");
    if resuming {
        std::fs::create_dir_all(&nested_dir)?;
        // The runtime fixture reads conversation.json for the root only.
        write_runtime_resume_state(&session_dir.join("conversation.json"), "root", 0)?;
        write_runtime_resume_state(&child_dir.join("conversation-state.json"), "A", 1)?;
        write_runtime_resume_state(&nested_dir.join("conversation-state.json"), "B", 2)?;
        assert!(!child_dir.join("tool-logs").exists());
        assert!(!nested_dir.join("tool-logs").exists());
    }

    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let server = test_server(socket_path.clone(), session_dir.clone(), owner_token);
    let (info, state) = runtime_snapshots(server, socket_path, owner_token).await?;
    assert!(info.active);
    assert_eq!(info.session_mode, SessionMode::Normal);
    assert_session_root_read_default(&state, &session_dir)?;
    assert!(state.session.contains(&cwd_key));
    let cwd_write_key = file_permission_key(SCOPE_FILE_WRITE, &cwd)?;
    assert!(!state.session.contains(&cwd_write_key));
    assert!(!state.session.iter().any(|key| key.tool == SCOPE_WEB_FETCH));
    assert_eq!(state.project, vec![project_grant]);
    assert_eq!(std::fs::read(&permissions_path)?, persisted_permissions);
    if resuming {
        assert!(child_dir.join("tool-logs").is_dir());
        assert!(nested_dir.join("tool-logs").is_dir());
    }
    Ok(())
}

#[tokio::test]
async fn new_runtime_permission_snapshot_has_only_session_root_default() -> anyhow::Result<()> {
    assert_normal_runtime_permission_defaults(false).await
}

#[tokio::test]
async fn resumed_runtime_permission_snapshot_has_only_session_root_default() -> anyhow::Result<()> {
    assert_normal_runtime_permission_defaults(true).await
}

#[tokio::test]
async fn server_run_removes_stale_socket_inside_startup_path_before_bind() -> anyhow::Result<()> {
    // Short module name keeps the Unix socket path under SUN_LEN.
    let dir = TestDir::new("r");
    // Redirect HOME so the startup cwd record + session index mirror never
    // touch the real home directory.
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let socket_path = dir.path().join("s");
    let stale_listener = UnixListener::bind(&socket_path)?;
    drop(stale_listener);
    assert!(socket_path.exists());

    let owner_token = "owner-token";
    let server = test_server(socket_path.clone(), dir.path().to_path_buf(), owner_token);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(server.run(Some(ready_tx)));

    ready_rx.await??;
    let response = send_socket_message(
        socket_path.clone(),
        &ClientMessage::AuthorizedShutdown {
            owner_token: owner_token.to_string(),
        },
    )
    .await?;
    assert!(matches!(response, Some(ServerMessage::Ack)));

    handle.await??;
    assert!(!socket_path.exists());
    Ok(())
}

/// Server start mirrors the recorded cwd into the per-project session index:
/// a fresh session gets its zero-byte marker under the project of the folder
/// the server recorded at startup.
#[tokio::test]
async fn server_start_writes_session_index_entry() -> anyhow::Result<()> {
    // Short module name keeps the Unix socket path under SUN_LEN.
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);

    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";

    let server = test_server(socket_path.clone(), session_dir.clone(), owner_token);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(server.run(Some(ready_tx)));
    ready_rx.await??;

    // The recorded cwd is the test process's current folder, so the entry
    // must appear under that project's sessions dir.
    let recorded = std::env::current_dir()?;
    let marker = project_sessions_dir(&recorded)?.join("abc123xy");
    assert!(
        marker.is_file(),
        "expected index marker at {}",
        marker.display()
    );
    assert_eq!(std::fs::metadata(&marker)?.len(), 0);

    let response = send_socket_message(
        socket_path,
        &ClientMessage::AuthorizedShutdown {
            owner_token: owner_token.to_string(),
        },
    )
    .await?;
    assert!(matches!(response, Some(ServerMessage::Ack)));
    handle.await??;
    Ok(())
}

/// When the session meta already records a cwd (folder A) and the server
/// starts in a different folder, the index entry stays under the recorded
/// cwd's project — never under the server's folder.
#[tokio::test]
async fn server_start_keeps_entry_under_recorded_cwd_for_cross_folder() -> anyhow::Result<()> {
    // Short module name keeps the Unix socket path under SUN_LEN.
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);

    // The session's recorded cwd differs from the folder the server runs in
    // (the test process's current folder).
    let folder_a = dir.path().join("folder-a");
    std::fs::create_dir_all(&folder_a)?;

    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let meta = SessionMeta {
        description: None,
        created_at: Some(1),
        last_active_at: Some(2),
        mode: SessionMode::Normal,
        cwd: Some(folder_a.to_str().unwrap().to_string()),
        name: None,
    };
    std::fs::write(
        session_dir.join("session-meta.json"),
        serde_json::to_string_pretty(&meta)?,
    )?;

    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let server = test_server(socket_path.clone(), session_dir.clone(), owner_token);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(server.run(Some(ready_tx)));
    ready_rx.await??;

    let marker = project_sessions_dir(&folder_a)?.join("abc123xy");
    assert!(
        marker.is_file(),
        "expected index marker under the recorded cwd at {}",
        marker.display()
    );

    let server_folder = std::env::current_dir()?;
    let foreign = project_sessions_dir(&server_folder)?.join("abc123xy");
    assert!(
        !foreign.exists(),
        "no entry may appear under the server's folder"
    );

    let response = send_socket_message(
        socket_path,
        &ClientMessage::AuthorizedShutdown {
            owner_token: owner_token.to_string(),
        },
    )
    .await?;
    assert!(matches!(response, Some(ServerMessage::Ack)));
    handle.await??;
    Ok(())
}
#[tokio::test]
async fn close_stale_running_tool_call_writes_cancelled_status() -> anyhow::Result<()> {
    let dir = TestDir::new("server_tests");
    let tool_call_id = "tool-1";
    let start = serde_json::json!({
        "id": 5,
        "msg": {
            "ToolMessageStart": {
                "tool_call_id": tool_call_id,
                "created_at": 0,
                "tool_name": "bash",
                "tool_args": "{}",
            }
        }
    });
    let line = serde_json::to_string(&start)?;
    tokio::fs::write(dir.path().join("display.jsonl"), format!("{line}\n")).await?;
    tokio::fs::write(
        dir.path().join(format!("tool-call-{tool_call_id}.jsonl")),
        format!("{line}\n"),
    )
    .await?;

    // A fresh conversation in this dir runs the epoch-file protocol: the
    // epoch file is created with 1 and the counter starts at 0.
    let client = test_conversation_client(dir.path()).await?;
    let root = dir.path().to_path_buf();
    let mut clients = HashMap::new();
    clients.insert(root.clone(), client.as_ref());

    close_stale_running_items(&root, &clients).await?;

    let status = tokio::fs::read_to_string(
        dir.path()
            .join(format!("tool-call-{tool_call_id}-status.txt")),
    )
    .await?;
    assert_eq!(status, "Cancelled");

    let display = tokio::fs::read_to_string(dir.path().join("display.jsonl")).await?;
    let last_line = display
        .lines()
        .last()
        .expect("display should contain synthetic end event");
    let end: BroadcastMessage = serde_json::from_str(last_line)?;
    // Synthetic end reserves the first id of epoch 1, above every legacy id
    // (< 2^32) persisted from earlier runs — no on-disk id scan is needed.
    assert_eq!(end.id.as_i64(), 1i64 << 32);
    assert!(matches!(
        end.msg,
        Message::ToolMessageEnd {
            end_status: MessageEndStatus::Cancelled,
            ..
        }
    ));

    // The same envelope is appended to the per-tool-call file.
    let tc = tokio::fs::read_to_string(dir.path().join(format!("tool-call-{tool_call_id}.jsonl")))
        .await?;
    let tc_end: BroadcastMessage = serde_json::from_str(tc.lines().last().expect("tool-call end"))?;
    assert_eq!(tc_end.id.as_i64(), 1i64 << 32);

    // The client's counter continues past the synthetic id: the next live
    // broadcast does not collide with the persisted synthetic event.
    assert_eq!(client.get_unique_id().as_i64(), (1i64 << 32) | 1);

    Ok(())
}

/// Legacy-format display.jsonl lines (old sessions with `msg_id` inside the
/// variant) must still be recognized, and the synthetic stale-close event is
/// written in the new envelope format with an id minted from the resumed
/// conversation's generator.
#[tokio::test]
async fn close_stale_legacy_format_line_migrates_to_envelope() -> anyhow::Result<()> {
    let dir = TestDir::new("server_tests");
    let legacy_line = serde_json::json!({
        "ToolMessageStart": {
            "msg_id": 1,
            "tool_call_id": "tool-1",
            "created_at": 0,
            "tool_name": "bash",
            "tool_args": "{}",
        }
    });
    tokio::fs::write(dir.path().join("display.jsonl"), format!("{legacy_line}\n")).await?;

    let client = test_conversation_client(dir.path()).await?;
    let root = dir.path().to_path_buf();
    let mut clients = HashMap::new();
    clients.insert(root.clone(), client.as_ref());

    close_stale_running_items(&root, &clients).await?;

    let display = tokio::fs::read_to_string(dir.path().join("display.jsonl")).await?;
    let last_line = display
        .lines()
        .last()
        .expect("display should contain synthetic end event");
    let end: BroadcastMessage = serde_json::from_str(last_line)?;
    // Legacy msg_id 1 is never scanned; the synthetic end gets the first id
    // of the resumed run's epoch 1, above every legacy id.
    assert_eq!(end.id.as_i64(), 1i64 << 32);
    assert!(matches!(
        end.msg,
        Message::ToolMessageEnd {
            end_status: MessageEndStatus::Cancelled,
            ..
        }
    ));

    Ok(())
}

/// Synthetic stale-close ids are minted from the dir's conversation client:
/// the epoch file (pre-bumped here to 5) controls the epoch and the counter
/// starts at 0 on every run, so synthetic ids never collide with persisted
/// ids from earlier epochs — no on-disk id scan is needed.
#[tokio::test]
async fn close_stale_synthetic_ids_come_from_conversation_epoch() -> anyhow::Result<()> {
    let dir = TestDir::new("server_tests");
    // Simulate a session that has already resumed several times.
    tokio::fs::write(dir.path().join("msg-id-epoch"), "5\n").await?;

    let tool_call_id = "tool-1";
    let start = serde_json::json!({
        "id": 5,
        "msg": {
            "ToolMessageStart": {
                "tool_call_id": tool_call_id,
                "created_at": 0,
                "tool_name": "bash",
                "tool_args": "{}",
            }
        }
    });
    let line = serde_json::to_string(&start)?;
    tokio::fs::write(dir.path().join("display.jsonl"), format!("{line}\n")).await?;

    // Starting the conversation bumps epoch 5 -> 6.
    let client = test_conversation_client(dir.path()).await?;
    assert_eq!(
        tokio::fs::read_to_string(dir.path().join("msg-id-epoch")).await?,
        "6\n"
    );

    let root = dir.path().to_path_buf();
    let mut clients = HashMap::new();
    clients.insert(root.clone(), client.as_ref());
    close_stale_running_items(&root, &clients).await?;

    let display = tokio::fs::read_to_string(dir.path().join("display.jsonl")).await?;
    let last_line = display
        .lines()
        .last()
        .expect("display should contain synthetic end event");
    let end: BroadcastMessage = serde_json::from_str(last_line)?;
    assert_eq!(end.id.as_i64(), 6i64 << 32);

    // The client's counter continues past the synthetic event; no collision.
    assert_eq!(client.get_unique_id().as_i64(), (6i64 << 32) | 1);

    Ok(())
}

/// An orphaned subagent dir (present on disk, but its conversation was not
/// resumed — missing/corrupt state) is never written again, so its synthetic
/// ids come from a fresh local generator starting at 0; resumed dirs keep
/// their own generators.
#[tokio::test]
async fn close_stale_orphaned_subagent_dir_uses_local_ids() -> anyhow::Result<()> {
    let dir = TestDir::new("server_tests");

    // Root dir with a resumed client (epoch 1).
    let root_start = serde_json::json!({
        "id": 1,
        "msg": {
            "ToolMessageStart": {
                "tool_call_id": "root-tool",
                "created_at": 0,
                "tool_name": "bash",
                "tool_args": "{}",
            }
        }
    });
    tokio::fs::write(
        dir.path().join("display.jsonl"),
        format!("{}\n", serde_json::to_string(&root_start)?),
    )
    .await?;
    let root_client = test_conversation_client(dir.path()).await?;

    // Orphaned subagent dir: display.jsonl exists but the conversation was
    // never resumed (no client in the map).
    let orphan = dir.path().join("subagent-orphan");
    tokio::fs::create_dir_all(&orphan).await?;
    let orphan_start = serde_json::json!({
        "id": 7,
        "msg": {
            "SubAgentStart": {
                "tool_call_id": "sa-tool",
                "conversation_id": "orphan",
                "description": "orphaned",
            }
        }
    });
    tokio::fs::write(
        orphan.join("display.jsonl"),
        format!("{}\n", serde_json::to_string(&orphan_start)?),
    )
    .await?;

    let root = dir.path().to_path_buf();
    let mut clients = HashMap::new();
    clients.insert(root.clone(), root_client.as_ref());
    close_stale_running_items(&root, &clients).await?;

    // Root's synthetic end uses the root client's generator.
    let root_display = tokio::fs::read_to_string(dir.path().join("display.jsonl")).await?;
    let root_end: BroadcastMessage =
        serde_json::from_str(root_display.lines().last().expect("root end"))?;
    assert_eq!(root_end.id.as_i64(), 1i64 << 32);
    assert!(matches!(
        root_end.msg,
        Message::ToolMessageEnd {
            end_status: MessageEndStatus::Cancelled,
            ..
        }
    ));

    // Orphan's synthetic end uses a fresh local counter starting at 0.
    let orphan_display = tokio::fs::read_to_string(orphan.join("display.jsonl")).await?;
    let orphan_end: BroadcastMessage =
        serde_json::from_str(orphan_display.lines().last().expect("orphan end"))?;
    assert_eq!(orphan_end.id.as_i64(), 0);
    assert!(matches!(
        orphan_end.msg,
        Message::SubAgentTurnEnd {
            end_status: MessageEndStatus::Cancelled,
            ..
        }
    ));

    Ok(())
}

/// The default /dev/null startup grants add session-scoped file_read + file_write.
#[tokio::test]
async fn dev_null_default_permissions_granted() -> anyhow::Result<()> {
    if !std::path::Path::new("/dev/null").exists() {
        // Non-Unix platform without /dev/null — nothing to test.
        return Ok(());
    }

    let dir = TestDir::new("r");
    let pm = Arc::new(llm_rs::permission::PermissionManager::new(
        dir.path().join("permissions.json"),
    ));
    crate::server::grant_dev_null_default_permissions(&pm).await?;

    let canonical = tokio::fs::canonicalize("/dev/null").await?;
    let value = canonical.to_str().unwrap().to_string();
    let session = pm.snapshot().session;
    for scope in [SCOPE_FILE_READ, SCOPE_FILE_WRITE] {
        assert!(
            session.iter().any(|k| {
                k.tool == scope && k.key == llm_rs::permission::KEY_PATH && k.value == value
            }),
            "expected session grant {scope}/path/{value}"
        );
    }
    assert!(
        pm.snapshot().pending.is_empty(),
        "default grants should not create pending requests"
    );
    Ok(())
}

/// A `SetSessionName` message stores the name in the session meta and replies `Ack`.
#[tokio::test]
async fn set_session_name_over_socket_writes_meta_and_acks() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);

    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";

    let handle = start_test_runtime(&socket_path, &session_dir, owner_token).await?;
    let response = send_socket_message(
        socket_path.clone(),
        &ClientMessage::SetSessionName {
            name: Some("my session".to_string()),
        },
    )
    .await?;
    assert!(matches!(response, Some(ServerMessage::Ack)));

    let meta = read_session_meta(&session_dir)?.expect("session meta after the write");
    assert_eq!(meta.name.as_deref(), Some("my session"));

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// An invalid name gets an `Error` reply and leaves the meta file byte-identical.
#[tokio::test]
async fn set_session_name_over_socket_rejects_invalid_name() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);

    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let meta = SessionMeta {
        description: Some("kept description".to_string()),
        created_at: Some(1),
        last_active_at: Some(2),
        mode: SessionMode::Normal,
        cwd: None,
        name: Some("kept name".to_string()),
    };
    let meta_path = session_dir.join("session-meta.json");
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta)?)?;

    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let handle = start_test_runtime(&socket_path, &session_dir, owner_token).await?;

    // The server records the cwd at startup, so snapshot the file after it is ready.
    let before = std::fs::read(&meta_path)?;

    let too_long = "a".repeat(crate::session::MAX_SESSION_NAME_CHARS + 1);
    let response = send_socket_message(
        socket_path.clone(),
        &ClientMessage::SetSessionName {
            name: Some(too_long),
        },
    )
    .await?;
    let Some(ServerMessage::Error { message }) = response else {
        anyhow::bail!("expected an error reply for an over-long name, got {response:?}");
    };
    assert!(
        message.contains("too long"),
        "unexpected error message: {message}"
    );

    let response = send_socket_message(
        socket_path.clone(),
        &ClientMessage::SetSessionName {
            name: Some("bad\nname".to_string()),
        },
    )
    .await?;
    let Some(ServerMessage::Error { message }) = response else {
        anyhow::bail!("expected an error reply for a control character, got {response:?}");
    };
    assert!(
        message.contains("control character"),
        "unexpected error message: {message}"
    );

    assert_eq!(std::fs::read(&meta_path)?, before, "the meta file changed");

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// A `SetTokenLimit` message stores the limit in the handle and writes the
/// decimal value to the limit file. A clear empties both.
#[tokio::test]
async fn set_token_limit_over_socket_writes_the_file_and_sets_the_handle() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let token_limit = auth::TokenLimit::default();
    let limit_file = session_dir.join("token_limit.txt");

    let handle = start_test_runtime_with_limit(
        &socket_path,
        &session_dir,
        owner_token,
        Some(token_limit.clone()),
    )
    .await?;

    for percent in [80u8, 1, 100] {
        let response = send_socket_message(
            socket_path.clone(),
            &ClientMessage::SetTokenLimit {
                limit_percent: Some(percent),
            },
        )
        .await?;
        assert!(
            matches!(response, Some(ServerMessage::Ack)),
            "expected an Ack for limit {percent}, got {response:?}"
        );
        assert_eq!(token_limit.get(), Some(percent));
        assert_eq!(std::fs::read_to_string(&limit_file)?, percent.to_string());
    }

    let response = send_socket_message(
        socket_path.clone(),
        &ClientMessage::SetTokenLimit {
            limit_percent: None,
        },
    )
    .await?;
    assert!(
        matches!(response, Some(ServerMessage::Ack)),
        "expected an Ack for the clear, got {response:?}"
    );
    assert_eq!(token_limit.get(), None);
    assert_eq!(std::fs::read_to_string(&limit_file)?, "");

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// Limit values outside 1 to 100 get an `Error` reply and change nothing.
#[tokio::test]
async fn set_token_limit_over_socket_rejects_values_out_of_range() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let token_limit = auth::TokenLimit::default();
    let limit_file = session_dir.join("token_limit.txt");

    let handle = start_test_runtime_with_limit(
        &socket_path,
        &session_dir,
        owner_token,
        Some(token_limit.clone()),
    )
    .await?;

    let response = send_socket_message(
        socket_path.clone(),
        &ClientMessage::SetTokenLimit {
            limit_percent: Some(80),
        },
    )
    .await?;
    assert!(matches!(response, Some(ServerMessage::Ack)));

    for percent in [0u8, 101, 255] {
        let response = send_socket_message(
            socket_path.clone(),
            &ClientMessage::SetTokenLimit {
                limit_percent: Some(percent),
            },
        )
        .await?;
        let Some(ServerMessage::Error { message }) = response else {
            anyhow::bail!("expected an error reply for limit {percent}, got {response:?}");
        };
        assert!(
            message.contains("between 1 and 100"),
            "unexpected error message for limit {percent}: {message}"
        );
        assert_eq!(token_limit.get(), Some(80));
        assert_eq!(std::fs::read_to_string(&limit_file)?, "80");
    }

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// Concurrent `SetTokenLimit` messages keep the limit file and the handle with
/// the same value.
#[tokio::test]
async fn concurrent_token_limit_updates_keep_the_file_and_the_handle_equal() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let token_limit = auth::TokenLimit::default();
    let limit_file = session_dir.join("token_limit.txt");

    let handle = start_test_runtime_with_limit(
        &socket_path,
        &session_dir,
        owner_token,
        Some(token_limit.clone()),
    )
    .await?;

    for round in 0..16u8 {
        let first = 1 + (round * 7) % 100;
        let second = 1 + (round * 7 + 50) % 100;
        let first_message = ClientMessage::SetTokenLimit {
            limit_percent: Some(first),
        };
        let second_message = ClientMessage::SetTokenLimit {
            limit_percent: Some(second),
        };
        let (first_response, second_response) = tokio::join!(
            send_socket_message(socket_path.clone(), &first_message),
            send_socket_message(socket_path.clone(), &second_message),
        );
        assert!(
            matches!(first_response?, Some(ServerMessage::Ack)),
            "expected an Ack for limit {first} in round {round}"
        );
        assert!(
            matches!(second_response?, Some(ServerMessage::Ack)),
            "expected an Ack for limit {second} in round {round}"
        );
        let file_text = std::fs::read_to_string(&limit_file)?;
        let handle_text = token_limit
            .get()
            .map(|value| value.to_string())
            .unwrap_or_default();
        assert_eq!(
            file_text, handle_text,
            "the file and the handle must match after round {round}"
        );
    }

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// A session without an OAuth usage source rejects set and clear commands.
#[tokio::test]
async fn set_token_limit_over_socket_rejects_a_non_oauth_session() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let limit_file = session_dir.join("token_limit.txt");

    let handle =
        start_test_runtime_with_limit(&socket_path, &session_dir, owner_token, None).await?;

    let expected = "token limit is only supported for claude-oauth and open-ai-oauth sessions";
    for limit_percent in [Some(80), None] {
        let response = send_socket_message(
            socket_path.clone(),
            &ClientMessage::SetTokenLimit { limit_percent },
        )
        .await?;
        let Some(ServerMessage::Error { message }) = response else {
            anyhow::bail!("expected an error reply, got {response:?}");
        };
        assert_eq!(message, expected);
    }
    assert_eq!(std::fs::read_to_string(&limit_file)?, "");

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// A limit file left by a previous run is empty after the runtime starts.
#[tokio::test]
async fn startup_clears_a_stale_token_limit_file() -> anyhow::Result<()> {
    let dir = TestDir::new("r");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home)?;
    let _home_guard = HomeGuard::set(&home);
    let session_dir = dir.path().join("abc123xy");
    std::fs::create_dir_all(&session_dir)?;
    let socket_path = dir.path().join("s");
    let owner_token = "owner-token";
    let limit_file = session_dir.join("token_limit.txt");
    std::fs::write(&limit_file, "80")?;
    let token_limit = auth::TokenLimit::default();

    let handle = start_test_runtime_with_limit(
        &socket_path,
        &session_dir,
        owner_token,
        Some(token_limit.clone()),
    )
    .await?;

    assert_eq!(std::fs::read_to_string(&limit_file)?, "");
    assert_eq!(token_limit.get(), None);

    shutdown_test_runtime(socket_path, owner_token, handle).await
}

/// The status text names the limit for a token limit wait and keeps the
/// provider text for a provider rate limit.
#[test]
fn rate_limit_status_text_formats_both_kinds() -> anyhow::Result<()> {
    let reset_secs = 1_780_000_000;
    let reset_at = chrono::DateTime::from_timestamp(reset_secs, 0)
        .ok_or_else(|| anyhow::anyhow!("test timestamp out of range"))?
        .with_timezone(&chrono::Local);
    let retry_at = reset_at.format("%Y-%m-%d %H:%M").to_string();

    assert_eq!(
        crate::server::rate_limit_status_text(reset_secs, RateLimitKind::Provider, None),
        Some(format!("Rate limited; retrying at {retry_at}"))
    );
    assert_eq!(
        crate::server::rate_limit_status_text(reset_secs, RateLimitKind::TokenLimit, Some(80)),
        Some(format!("Token limit 80% reached; retrying at {retry_at}"))
    );
    assert_eq!(
        crate::server::rate_limit_status_text(reset_secs, RateLimitKind::TokenLimit, None),
        Some(format!("Rate limited; retrying at {retry_at}"))
    );
    assert_eq!(
        crate::server::rate_limit_status_text(i64::MAX, RateLimitKind::TokenLimit, Some(80)),
        None
    );
    Ok(())
}
