use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use llm_rs::conversation::{Message, MessageEndStatus};
use tcode_encoding::split_lines;

use crate::subagent_tree::{NodeStatus, NodeType, TreeState, watch_session};
use crate::tree_nav::TreeNav;

/// Each test owns its directory and removes it on success or panic.
struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new() -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-tmp/subagent_tree");
        fs::create_dir_all(&root)?;
        let dir = root.join(uuid::Uuid::new_v4().to_string());
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let guard = Self(dir);
        fs::create_dir_all(guard.path())?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn tree(&self) -> TreeState {
        TreeState::new(self.0.clone(), "test-session".to_string())
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = ?self.0, %error, "Failed to remove test directory");
        }
    }
}

fn append_events(dir: &Path, messages: &[Message]) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("display.jsonl"))?;
    for message in messages {
        serde_json::to_writer(&mut file, message)?;
        writeln!(file)?;
    }
    Ok(())
}

fn subagent_start(id: &str) -> Message {
    Message::SubAgentStart {
        tool_call_id: format!("spawn-{id}"),
        conversation_id: id.to_string(),
        description: format!("Task for {id}"),
    }
}

fn subagent_end(id: &str, status: MessageEndStatus) -> Message {
    Message::SubAgentEnd {
        conversation_id: id.to_string(),
        end_status: status,
        response: Arc::new(String::new()),
        input_tokens: 10,
        output_tokens: 20,
    }
}

fn subagent_turn_end(id: &str, status: MessageEndStatus) -> Message {
    Message::SubAgentTurnEnd {
        conversation_id: id.to_string(),
        end_status: status,
        response: Arc::new(String::new()),
        input_tokens: 10,
        output_tokens: 20,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
    }
}

fn tool_start(id: &str) -> Message {
    Message::ToolMessageStart {
        tool_call_id: id.to_string(),
        created_at: 0,
        tool_name: "bash".to_string(),
        tool_args: r#"{"command":"pwd"}"#.to_string(),
    }
}

fn tool_end(id: &str, status: MessageEndStatus) -> Message {
    Message::ToolMessageEnd {
        tool_call_id: id.to_string(),
        end_status: status,
        input_tokens: 10,
        output_tokens: 20,
    }
}

#[test]
fn split_char_across_appends_roundtrips() -> Result<()> {
    let mut buffer = Vec::new();
    let first = split_lines(&mut buffer, b"data: \xe4\xb8");
    assert!(first.is_empty(), "no complete line after the first append");
    assert_eq!(buffer, b"data: \xe4\xb8");

    let lines = split_lines(&mut buffer, b"\x96\nnext");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0], b"data: \xe4\xb8\x96");
    let decoded = std::str::from_utf8(&lines[0])?;
    assert_eq!(decoded, "data: 世");
    assert!(!decoded.contains('\u{FFFD}'), "no replacement characters");
    assert_eq!(buffer, b"next");
    Ok(())
}

#[test]
fn invalid_line_is_detectable() -> Result<()> {
    let mut buffer = Vec::new();
    let lines = split_lines(&mut buffer, b"valid line\nbad \xff line\n");
    assert_eq!(lines.len(), 2);
    assert!(std::str::from_utf8(&lines[0]).is_ok());
    let Err(error) = std::str::from_utf8(&lines[1]) else {
        bail!("invalid line was accepted as UTF-8");
    };
    assert_eq!(error.error_len(), Some(1));
    assert!(buffer.is_empty());
    Ok(())
}

#[test]
fn dual_parse_new_and_legacy_lines() -> Result<()> {
    let dir = TestDir::new()?;
    let display_file = dir.path().join("display.jsonl");
    let new_format = r#"{"id": 5, "msg": {"AssistantToolCallStart": {"tool_call_index": 0, "tool_call_id": "t1", "tool_name": "bash", "created_at": 0}}}"#;
    let legacy_format = r#"{"AssistantToolCallStart": {"msg_id": 3, "tool_call_index": 1, "tool_call_id": "t2", "tool_name": "bash", "created_at": 0}}"#;
    let mut file = File::create(&display_file)?;
    writeln!(file, "{new_format}")?;
    writeln!(file, "{legacy_format}")?;
    drop(file);

    let mut state = dir.tree();
    state.read_file(&display_file);
    for id in ["t1", "t2"] {
        assert!(state.nodes().iter().any(|node| {
            matches!(&node.kind, NodeType::ToolCall { tool_call_id, .. } if tool_call_id == id)
        }));
    }
    Ok(())
}

#[test]
fn running_subagent_tree_keeps_running_subagent_and_description() -> Result<()> {
    let dir = TestDir::new()?;
    let description = "Inspect the request path 世界...";
    append_events(
        dir.path(),
        &[Message::SubAgentStart {
            tool_call_id: "spawn-agent".to_string(),
            conversation_id: "agent".to_string(),
            description: description.to_string(),
        }],
    )?;
    let mut state = dir.tree();
    state.full_refresh();

    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].conversation_id, "agent");
    assert_eq!(snapshots[0].description, description);
    assert_eq!(snapshots[0].status, NodeStatus::Running);
    assert!(snapshots[0].children.is_empty());
    assert!(state.has_running_subagent());
    Ok(())
}

#[test]
fn running_subagent_tree_drops_finished_subagents() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            subagent_start("done"),
            subagent_end("done", MessageEndStatus::Succeeded),
            subagent_start("failed"),
            subagent_end("failed", MessageEndStatus::Failed),
            subagent_start("cancelled"),
            subagent_end("cancelled", MessageEndStatus::Cancelled),
            subagent_start("denied"),
            subagent_end("denied", MessageEndStatus::UserDenied),
            subagent_start("idle"),
            subagent_turn_end("idle", MessageEndStatus::Succeeded),
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert!(state.running_subagent_tree().is_empty());
    assert!(!state.has_running_subagent());
    Ok(())
}

#[test]
fn running_subagent_tree_keeps_finished_ancestor_with_running_child() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            subagent_start("parent"),
            subagent_end("parent", MessageEndStatus::Succeeded),
        ],
    )?;
    append_events(
        &dir.path().join("subagent-parent"),
        &[subagent_start("child")],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].conversation_id, "parent");
    assert_eq!(snapshots[0].status, NodeStatus::Succeeded);
    assert_eq!(snapshots[0].children.len(), 1);
    assert_eq!(snapshots[0].children[0].conversation_id, "child");
    assert_eq!(snapshots[0].children[0].status, NodeStatus::Running);
    assert!(state.has_running_subagent());
    Ok(())
}

#[test]
fn running_subagent_tree_preserves_three_levels_and_sibling_order() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[subagent_start("parent"), subagent_start("sibling")],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    let parent_dir = dir.path().join("subagent-parent");
    append_events(
        &parent_dir,
        &[subagent_start("child"), subagent_start("child-sibling")],
    )?;
    state.incremental_update();
    append_events(
        &parent_dir.join("subagent-child"),
        &[
            subagent_start("grandchild"),
            subagent_start("grandchild-sibling"),
        ],
    )?;
    state.incremental_update();

    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].conversation_id, "parent");
    assert_eq!(snapshots[1].conversation_id, "sibling");
    let children = &snapshots[0].children;
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].conversation_id, "child");
    assert_eq!(children[1].conversation_id, "child-sibling");
    let grandchildren = &children[0].children;
    assert_eq!(grandchildren.len(), 2);
    assert_eq!(grandchildren[0].conversation_id, "grandchild");
    assert_eq!(grandchildren[1].conversation_id, "grandchild-sibling");

    let before = snapshots;
    state.move_down();
    state.toggle_collapse();
    state.toggle_filter();
    assert_eq!(state.running_subagent_tree(), before);
    Ok(())
}

#[test]
fn running_subagent_tree_excludes_root_and_nested_tool_calls() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[tool_start("root-tool"), subagent_start("agent")],
    )?;
    append_events(
        &dir.path().join("subagent-agent"),
        &[tool_start("nested-tool")],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].conversation_id, "agent");
    assert!(snapshots[0].children.is_empty());

    append_events(
        dir.path(),
        &[subagent_end("agent", MessageEndStatus::Succeeded)],
    )?;
    state.incremental_update();
    assert!(state.running_subagent_tree().is_empty());
    Ok(())
}

#[test]
fn pending_approval_count_counts_root_tool_and_clears_on_approval() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            tool_start("tool"),
            Message::ToolRequestPermission {
                tool_call_id: "tool".to_string(),
            },
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert_eq!(state.pending_approval_count(), 1);
    assert!(state.has_running_root_tool());
    append_events(
        dir.path(),
        &[Message::ToolPermissionApproved {
            tool_call_id: "tool".to_string(),
        }],
    )?;
    state.incremental_update();
    assert_eq!(state.pending_approval_count(), 0);
    Ok(())
}

#[test]
fn pending_approval_count_counts_highest_permission_in_each_branch() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            tool_start("root-tool"),
            Message::ToolRequestPermission {
                tool_call_id: "root-tool".to_string(),
            },
            subagent_start("parent"),
            Message::SubAgentWaitingPermission {
                conversation_id: "parent".to_string(),
            },
        ],
    )?;
    let parent_dir = dir.path().join("subagent-parent");
    append_events(
        &parent_dir,
        &[
            tool_start("nested-tool"),
            Message::ToolRequestPermission {
                tool_call_id: "nested-tool".to_string(),
            },
            subagent_start("child"),
            Message::SubAgentWaitingPermission {
                conversation_id: "child".to_string(),
            },
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert_eq!(state.pending_approval_count(), 2);
    assert_eq!(
        state.running_subagent_tree()[0].status,
        NodeStatus::Permission
    );

    append_events(
        dir.path(),
        &[Message::SubAgentPermissionApproved {
            conversation_id: "parent".to_string(),
        }],
    )?;
    state.incremental_update();
    assert_eq!(state.pending_approval_count(), 3);

    append_events(
        dir.path(),
        &[Message::ToolPermissionApproved {
            tool_call_id: "root-tool".to_string(),
        }],
    )?;
    append_events(
        &parent_dir,
        &[
            Message::ToolPermissionApproved {
                tool_call_id: "nested-tool".to_string(),
            },
            Message::SubAgentPermissionApproved {
                conversation_id: "child".to_string(),
            },
        ],
    )?;
    state.incremental_update();
    assert_eq!(state.pending_approval_count(), 0);
    Ok(())
}

#[test]
fn denied_subagent_permission_clears_with_denied_child_tool() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            subagent_start("agent"),
            Message::SubAgentWaitingPermission {
                conversation_id: "agent".to_string(),
            },
        ],
    )?;
    let agent_dir = dir.path().join("subagent-agent");
    append_events(
        &agent_dir,
        &[
            tool_start("tool"),
            Message::ToolRequestPermission {
                tool_call_id: "tool".to_string(),
            },
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert_eq!(state.pending_approval_count(), 1);
    append_events(
        dir.path(),
        &[Message::SubAgentPermissionDenied {
            conversation_id: "agent".to_string(),
        }],
    )?;
    append_events(
        &agent_dir,
        &[tool_end("tool", MessageEndStatus::UserDenied)],
    )?;
    state.incremental_update();
    assert_eq!(state.pending_approval_count(), 0);
    assert_eq!(state.running_subagent_tree()[0].status, NodeStatus::Running);
    Ok(())
}

#[test]
fn has_running_root_tool_tracks_generation_execution_and_completion() -> Result<()> {
    let dir = TestDir::new()?;
    let mut state = dir.tree();
    assert!(!state.has_running_root_tool());
    append_events(
        dir.path(),
        &[Message::AssistantToolCallStart {
            tool_call_index: 0,
            tool_call_id: "tool".to_string(),
            tool_name: "bash".to_string(),
            created_at: 0,
        }],
    )?;
    state.full_refresh();
    assert!(state.has_running_root_tool());
    assert!(!state.has_running_subagent());
    append_events(dir.path(), &[tool_start("tool")])?;
    state.incremental_update();
    assert!(state.has_running_root_tool());
    assert_eq!(state.nodes().len(), 2);
    append_events(dir.path(), &[tool_end("tool", MessageEndStatus::Succeeded)])?;
    state.incremental_update();
    assert!(!state.has_running_root_tool());
    Ok(())
}

fn tool_input_start(id: &str) -> Message {
    Message::AssistantToolCallStart {
        tool_call_index: 0,
        tool_call_id: id.to_string(),
        tool_name: "bash".to_string(),
        created_at: 0,
    }
}

fn subagent_input_start(id: &str) -> Message {
    Message::SubAgentInputStart {
        tool_call_index: 1,
        tool_call_id: id.to_string(),
        tool_name: "subagent".to_string(),
        created_at: 0,
    }
}

fn assistant_end(end_status: MessageEndStatus, tool_call_count: usize) -> Message {
    let error = (end_status == MessageEndStatus::Failed).then(|| "Stream failed".to_string());
    Message::AssistantMessageEnd {
        end_status,
        error,
        input_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        aggregate_input_tokens: 0,
        aggregate_output_tokens: 0,
        aggregate_cache_creation_tokens: 0,
        aggregate_cache_read_tokens: 0,
        tool_call_count,
    }
}

fn node_statuses(state: &TreeState) -> Vec<NodeStatus> {
    state
        .nodes()
        .iter()
        .filter_map(|node| match &node.kind {
            NodeType::ToolCall { status, .. } | NodeType::SubAgent { status, .. } => {
                Some(status.clone())
            }
            NodeType::Root { .. } => None,
        })
        .collect()
}

fn assert_abandoned_generation_settles(
    end_status: MessageEndStatus,
    expected: NodeStatus,
    tool_call_count: usize,
) -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            tool_input_start("tool"),
            subagent_input_start("spawn-agent"),
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert!(state.has_running_root_tool());
    assert!(state.has_running_subagent());
    assert_eq!(
        node_statuses(&state),
        [NodeStatus::Generating, NodeStatus::Generating]
    );

    let mut file = OpenOptions::new()
        .append(true)
        .open(dir.path().join("display.jsonl"))?;
    let envelope = serde_json::json!({
        "id": 5,
        "msg": assistant_end(end_status, tool_call_count),
    });
    serde_json::to_writer(&mut file, &envelope)?;
    writeln!(file)?;
    drop(file);
    state.incremental_update();
    assert_eq!(node_statuses(&state), [expected.clone(), expected.clone()]);
    assert!(!state.has_running_root_tool());
    assert!(!state.has_running_subagent());
    assert!(state.running_subagent_tree().is_empty());
    state.toggle_filter();
    assert!(state.visible().is_empty());

    state.full_refresh();
    assert_eq!(node_statuses(&state), [expected.clone(), expected]);
    assert!(!state.has_running_root_tool());
    assert!(!state.has_running_subagent());
    assert!(state.visible().is_empty());
    Ok(())
}

#[test]
fn cancelled_assistant_completion_settles_argument_nodes() -> Result<()> {
    assert_abandoned_generation_settles(MessageEndStatus::Cancelled, NodeStatus::Cancelled, 0)
}

#[test]
fn failed_assistant_completion_settles_argument_nodes() -> Result<()> {
    for tool_call_count in [0, 2] {
        assert_abandoned_generation_settles(
            MessageEndStatus::Failed,
            NodeStatus::Failed,
            tool_call_count,
        )?;
    }
    Ok(())
}

#[test]
fn timed_out_assistant_completion_settles_argument_nodes() -> Result<()> {
    assert_abandoned_generation_settles(MessageEndStatus::Timeout, NodeStatus::Failed, 0)
}

#[test]
fn unsuccessful_assistant_completion_preserves_started_and_finished_work() -> Result<()> {
    for (end_status, expected) in [
        (MessageEndStatus::Cancelled, NodeStatus::Cancelled),
        (MessageEndStatus::Failed, NodeStatus::Failed),
        (MessageEndStatus::Timeout, NodeStatus::Failed),
    ] {
        let dir = TestDir::new()?;
        append_events(
            dir.path(),
            &[
                tool_input_start("abandoned-tool"),
                subagent_input_start("abandoned-agent"),
                tool_start("running-tool"),
                tool_start("permission-tool"),
                Message::ToolRequestPermission {
                    tool_call_id: "permission-tool".to_string(),
                },
                subagent_start("running-agent"),
                subagent_start("permission-agent"),
                Message::SubAgentWaitingPermission {
                    conversation_id: "permission-agent".to_string(),
                },
                subagent_start("idle-agent"),
                subagent_turn_end("idle-agent", MessageEndStatus::Succeeded),
                tool_start("finished-tool"),
                tool_end("finished-tool", MessageEndStatus::Succeeded),
                subagent_start("finished-agent"),
                subagent_end("finished-agent", MessageEndStatus::Failed),
            ],
        )?;
        let mut state = dir.tree();
        state.full_refresh();
        let before = node_statuses(&state);
        append_events(dir.path(), &[assistant_end(end_status, 0)])?;
        state.incremental_update();
        let after = node_statuses(&state);
        assert_eq!(&after[..2], &[expected.clone(), expected]);
        assert_eq!(&after[2..], &before[2..]);
        assert!(state.has_running_root_tool());
        assert!(state.has_running_subagent());
        assert_eq!(state.pending_approval_count(), 2);
        assert_eq!(state.running_subagent_tree().len(), 2);
    }
    Ok(())
}

#[test]
fn unsuccessful_assistant_completion_is_scoped_to_its_conversation() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            tool_input_start("root-tool"),
            subagent_input_start("root-placeholder"),
            subagent_start("parent"),
            subagent_start("sibling"),
        ],
    )?;
    let parent_dir = dir.path().join("subagent-parent");
    append_events(
        &parent_dir,
        &[
            tool_input_start("parent-tool"),
            subagent_input_start("parent-placeholder"),
            subagent_start("child"),
        ],
    )?;
    append_events(
        &parent_dir.join("subagent-child"),
        &[
            tool_input_start("child-tool"),
            subagent_input_start("child-placeholder"),
        ],
    )?;
    append_events(
        &dir.path().join("subagent-sibling"),
        &[
            tool_input_start("sibling-tool"),
            subagent_input_start("sibling-placeholder"),
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    let before = node_statuses(&state);
    assert_eq!(
        before
            .iter()
            .filter(|s| **s == NodeStatus::Generating)
            .count(),
        8
    );
    append_events(
        &parent_dir,
        &[assistant_end(MessageEndStatus::Cancelled, 0)],
    )?;
    state.incremental_update();
    let statuses = node_statuses(&state);
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == NodeStatus::Generating)
            .count(),
        6
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == NodeStatus::Cancelled)
            .count(),
        2
    );
    let parent = state
        .nodes()
        .iter()
        .find(|node| matches!(&node.kind, NodeType::SubAgent { conversation_id, .. } if conversation_id == "parent"))
        .ok_or_else(|| anyhow::anyhow!("missing parent"))?;
    let parent_arguments: Vec<_> = parent
        .children
        .iter()
        .filter_map(|&child| match &state.nodes()[child].kind {
            NodeType::ToolCall { status, .. } => Some(status.clone()),
            NodeType::SubAgent {
                conversation_id,
                status,
                ..
            } if conversation_id.is_empty() => Some(status.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        parent_arguments,
        [NodeStatus::Cancelled, NodeStatus::Cancelled]
    );
    append_events(dir.path(), &[assistant_end(MessageEndStatus::Failed, 0)])?;
    state.incremental_update();
    let statuses = node_statuses(&state);
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == NodeStatus::Generating)
            .count(),
        4
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == NodeStatus::Cancelled)
            .count(),
        2
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == NodeStatus::Failed)
            .count(),
        2
    );
    assert!(state.has_running_subagent());
    assert!(!state.has_running_root_tool());
    Ok(())
}

#[test]
fn successful_assistant_completion_keeps_arguments_until_start_events() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            tool_input_start("tool"),
            subagent_input_start("spawn-agent"),
            assistant_end(MessageEndStatus::Succeeded, 2),
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert_eq!(
        node_statuses(&state),
        [NodeStatus::Generating, NodeStatus::Generating]
    );
    assert!(state.has_running_root_tool());
    assert!(state.has_running_subagent());
    append_events(dir.path(), &[tool_start("tool"), subagent_start("agent")])?;
    state.incremental_update();
    assert_eq!(
        node_statuses(&state),
        [NodeStatus::Running, NodeStatus::Running]
    );
    assert_eq!(state.running_subagent_tree()[0].conversation_id, "agent");
    append_events(
        dir.path(),
        &[
            tool_end("tool", MessageEndStatus::Succeeded),
            subagent_end("agent", MessageEndStatus::Succeeded),
        ],
    )?;
    state.incremental_update();
    assert_eq!(
        node_statuses(&state),
        [NodeStatus::Succeeded, NodeStatus::Succeeded]
    );
    assert!(!state.has_running_root_tool());
    assert!(!state.has_running_subagent());
    Ok(())
}

#[test]
fn nested_tool_is_not_a_root_tool() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(dir.path(), &[subagent_start("agent")])?;
    append_events(
        &dir.path().join("subagent-agent"),
        &[tool_start("nested-tool")],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    assert!(!state.has_running_root_tool());
    assert!(state.has_running_subagent());
    Ok(())
}

#[test]
fn has_running_subagent_tracks_placeholder_idle_and_continue() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[Message::SubAgentInputStart {
            tool_call_index: 0,
            tool_call_id: "spawn-agent".to_string(),
            tool_name: "subagent".to_string(),
            created_at: 0,
        }],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    let placeholder = state.running_subagent_tree();
    assert_eq!(placeholder.len(), 1);
    assert_eq!(placeholder[0].conversation_id, "");
    assert_eq!(placeholder[0].description, "");
    assert_eq!(placeholder[0].status, NodeStatus::Generating);
    assert!(state.has_running_subagent());
    append_events(
        dir.path(),
        &[
            subagent_start("agent"),
            subagent_turn_end("agent", MessageEndStatus::Succeeded),
        ],
    )?;
    state.incremental_update();
    assert!(!state.has_running_subagent());
    append_events(
        dir.path(),
        &[Message::SubAgentContinue {
            tool_call_id: "continue-agent".to_string(),
            conversation_id: "agent".to_string(),
            description: "Follow-up task".to_string(),
        }],
    )?;
    state.incremental_update();
    let snapshots = state.running_subagent_tree();
    assert!(state.has_running_subagent());
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].conversation_id, "agent");
    assert_eq!(snapshots[0].description, "Task for agent");
    assert_eq!(snapshots[0].status, NodeStatus::Running);
    assert_eq!(state.nodes().len(), 2);
    Ok(())
}

#[test]
fn running_views_ignore_detached_duplicate_after_placeholder_merge() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[Message::SubAgentInputStart {
            tool_call_index: 0,
            tool_call_id: "spawn-agent".to_string(),
            tool_name: "subagent".to_string(),
            created_at: 0,
        }],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    append_events(&dir.path().join("subagent-agent"), &[])?;
    append_events(
        dir.path(),
        &[
            subagent_start("agent"),
            subagent_end("agent", MessageEndStatus::Succeeded),
        ],
    )?;
    state.incremental_update();
    assert!(state.running_subagent_tree().is_empty());
    assert!(!state.has_running_subagent());
    assert_eq!(state.visible().len(), 1);
    Ok(())
}

#[test]
fn running_status_mapping_covers_all_statuses() {
    for status in [
        NodeStatus::Generating,
        NodeStatus::Running,
        NodeStatus::Permission,
    ] {
        assert!(status.is_running(), "{status:?}");
    }
    for status in [
        NodeStatus::Idle,
        NodeStatus::Succeeded,
        NodeStatus::Failed,
        NodeStatus::Cancelled,
        NodeStatus::Denied,
    ] {
        assert!(!status.is_running(), "{status:?}");
    }
}

#[test]
fn subagent_end_status_mapping_is_preserved_for_ancestors() -> Result<()> {
    for (end_status, expected) in [
        (MessageEndStatus::Succeeded, NodeStatus::Succeeded),
        (MessageEndStatus::Failed, NodeStatus::Failed),
        (MessageEndStatus::Timeout, NodeStatus::Failed),
        (MessageEndStatus::Cancelled, NodeStatus::Cancelled),
        (MessageEndStatus::UserDenied, NodeStatus::Failed),
    ] {
        let dir = TestDir::new()?;
        append_events(
            dir.path(),
            &[subagent_start("parent"), subagent_end("parent", end_status)],
        )?;
        append_events(
            &dir.path().join("subagent-parent"),
            &[subagent_start("child")],
        )?;
        let mut state = dir.tree();
        state.full_refresh();
        assert_eq!(state.running_subagent_tree()[0].status, expected);
    }
    Ok(())
}

#[test]
fn discovered_subagent_has_empty_description_until_start_event() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(&dir.path().join("subagent-agent"), &[])?;
    let mut state = dir.tree();
    state.full_refresh();
    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots[0].conversation_id, "agent");
    assert_eq!(snapshots[0].description, "");
    assert_eq!(snapshots[0].status, NodeStatus::Running);
    Ok(())
}

#[test]
fn tree_navigation_filter_collapse_and_order_are_preserved() -> Result<()> {
    let dir = TestDir::new()?;
    append_events(
        dir.path(),
        &[
            tool_start("old-running"),
            subagent_start("parent"),
            tool_start("new-done"),
            tool_end("new-done", MessageEndStatus::Succeeded),
        ],
    )?;
    let mut state = dir.tree();
    state.full_refresh();
    append_events(&dir.path().join("subagent-parent"), &[tool_start("child")])?;
    state.incremental_update();
    let visible: Vec<&str> = state
        .visible()
        .iter()
        .map(|&idx| match &state.nodes()[idx].kind {
            NodeType::ToolCall { tool_call_id, .. } => tool_call_id.as_str(),
            NodeType::SubAgent {
                conversation_id, ..
            } => conversation_id.as_str(),
            NodeType::Root { session_id } => session_id.as_str(),
        })
        .collect();
    assert_eq!(visible, ["parent", "child", "old-running", "new-done"]);
    state.toggle_collapse();
    assert_eq!(state.visible().len(), 3);
    state.move_down();
    state.move_down();
    state.toggle_filter();
    assert!(state.filter_active_only());
    assert_eq!(state.visible().len(), 2);
    assert_eq!(state.selected(), 1);
    state.move_up();
    state.toggle_collapse();
    assert_eq!(state.visible().len(), 3);
    assert_eq!(state.node_session(0)?, Some("test-session".to_string()));
    let parent = state.visible()[0];
    assert_eq!(
        state.node_session(parent)?,
        Some("test-session/subagent-parent".to_string())
    );
    Ok(())
}

#[test]
fn read_file_preserves_utf8_split_across_appends_and_refresh() -> Result<()> {
    let dir = TestDir::new()?;
    let message = Message::SubAgentStart {
        tool_call_id: "spawn-agent".to_string(),
        conversation_id: "agent".to_string(),
        description: "Inspect 世界".to_string(),
    };
    let mut bytes = serde_json::to_vec(&message)?;
    bytes.push(b'\n');
    let split = bytes
        .iter()
        .position(|&byte| byte == 0xe4)
        .ok_or_else(|| anyhow::anyhow!("fixture has no multibyte character"))?
        + 1;
    let display_file = dir.path().join("display.jsonl");
    fs::write(&display_file, &bytes[..split])?;
    let mut state = dir.tree();
    state.full_refresh();
    assert!(state.running_subagent_tree().is_empty());
    let mut file = OpenOptions::new().append(true).open(&display_file)?;
    file.write_all(&bytes[split..])?;
    drop(file);
    state.incremental_update();
    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].description, "Inspect 世界");
    state.incremental_update();
    assert_eq!(state.running_subagent_tree(), snapshots);
    state.full_refresh();
    assert_eq!(state.running_subagent_tree(), snapshots);
    Ok(())
}

#[test]
fn read_file_skips_invalid_utf8_and_keeps_later_events() -> Result<()> {
    let dir = TestDir::new()?;
    fs::write(dir.path().join("display.jsonl"), b"bad \xff line\n")?;
    append_events(dir.path(), &[subagent_start("agent")])?;
    let mut state = dir.tree();
    state.full_refresh();
    let snapshots = state.running_subagent_tree();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].description, "Task for agent");
    Ok(())
}

#[test]
fn session_watcher_reports_nested_file_changes() -> Result<()> {
    let dir = TestDir::new()?;
    let subagent_dir = dir.path().join("subagent-agent");
    fs::create_dir_all(&subagent_dir)?;
    let (sender, receiver) = std::sync::mpsc::channel();
    let _watcher = watch_session(dir.path(), move |event| {
        if sender.send(event).is_err() {
            tracing::debug!("Test watcher channel closed");
        }
    })?;
    append_events(&subagent_dir, &[tool_start("tool")])?;
    let target = subagent_dir.join("display.jsonl");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(event)) if event.paths.contains(&target) => return Ok(()),
            Ok(Ok(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Err(error)) => return Err(error.into()),
            Err(error) => return Err(error.into()),
        }
    }
    bail!("No nested file event received within five seconds")
}

#[test]
fn session_watcher_propagates_registration_error() -> Result<()> {
    let dir = TestDir::new()?;
    assert!(watch_session(&dir.path().join("missing"), |_| {}).is_err());
    Ok(())
}
