use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::Result;
use llm_rs::conversation::{BroadcastMessage, Message, MessageEndStatus};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tcode_encoding::{path_to_str, split_lines};

use crate::tree_nav::TreeNav;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeStatus {
    Generating,
    Running,
    Idle,
    Succeeded,
    Failed,
    Cancelled,
    Permission,
    Denied,
}

impl NodeStatus {
    pub(crate) fn is_running(&self) -> bool {
        matches!(self, Self::Generating | Self::Running | Self::Permission)
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Denied
        )
    }

    fn from_end_status(status: &MessageEndStatus) -> Self {
        match status {
            MessageEndStatus::Succeeded => Self::Succeeded,
            MessageEndStatus::Failed | MessageEndStatus::Timeout => Self::Failed,
            MessageEndStatus::Cancelled => Self::Cancelled,
            MessageEndStatus::UserDenied => Self::Denied,
        }
    }

    fn from_subagent_end_status(status: &MessageEndStatus) -> Self {
        // A denied child tool does not make the whole subagent denied.
        match status {
            MessageEndStatus::UserDenied => Self::Failed,
            _ => Self::from_end_status(status),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum NodeType {
    Root {
        session_id: String,
    },
    ToolCall {
        tool_call_id: String,
        tool_name: String,
        tool_args: String,
        status: NodeStatus,
        input_tokens: i32,
        output_tokens: i32,
    },
    SubAgent {
        conversation_id: String,
        description: String,
        status: NodeStatus,
        input_tokens: i32,
        output_tokens: i32,
    },
}

impl NodeType {
    fn status(&self) -> Option<&NodeStatus> {
        match self {
            Self::Root { .. } => None,
            Self::ToolCall { status, .. } | Self::SubAgent { status, .. } => Some(status),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TreeNode {
    pub(crate) kind: NodeType,
    pub(crate) depth: usize,
    pub(crate) children: Vec<usize>,
    pub(crate) collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentSnapshot {
    pub(crate) conversation_id: String,
    pub(crate) description: String,
    pub(crate) status: NodeStatus,
    pub(crate) children: Vec<SubagentSnapshot>,
}

struct FileTracker {
    offset: u64,
    /// Raw bytes of the trailing incomplete line, kept between reads.
    line_buffer: Vec<u8>,
    owner_node: usize,
}

pub(crate) struct TreeState {
    arena: Vec<TreeNode>,
    visible: Vec<usize>,
    selected: usize,
    filter_active_only: bool,
    file_trackers: HashMap<PathBuf, FileTracker>,
    dir_to_node: HashMap<PathBuf, usize>,
    tool_call_idx: HashMap<String, usize>,
    conversation_idx: HashMap<String, usize>,
    /// Placeholder subagents indexed by the tool call that creates them.
    subagent_tc_idx: HashMap<String, usize>,
    session_dir: PathBuf,
    session_id: String,
}

impl TreeState {
    pub(crate) fn new(session_dir: PathBuf, session_id: String) -> Self {
        let mut state = Self {
            arena: vec![TreeNode {
                kind: NodeType::Root {
                    session_id: session_id.clone(),
                },
                depth: 0,
                children: Vec::new(),
                collapsed: false,
            }],
            visible: Vec::new(),
            selected: 0,
            filter_active_only: false,
            file_trackers: HashMap::new(),
            dir_to_node: HashMap::new(),
            tool_call_idx: HashMap::new(),
            conversation_idx: HashMap::new(),
            subagent_tc_idx: HashMap::new(),
            session_dir: session_dir.clone(),
            session_id,
        };
        state.dir_to_node.insert(session_dir.clone(), 0);
        state.file_trackers.insert(
            session_dir.join("display.jsonl"),
            FileTracker {
                offset: 0,
                line_buffer: Vec::new(),
                owner_node: 0,
            },
        );
        state
    }

    pub(crate) fn nodes(&self) -> &[TreeNode] {
        &self.arena
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(crate) fn node_session(&self, node_idx: usize) -> Result<Option<String>> {
        let Some(dir) = self
            .dir_to_node
            .iter()
            .find_map(|(dir, &idx)| (idx == node_idx).then_some(dir))
        else {
            return Ok(None);
        };
        let Ok(relative) = dir.strip_prefix(&self.session_dir) else {
            return Ok(None);
        };
        if relative.as_os_str().is_empty() {
            Ok(Some(self.session_id.clone()))
        } else {
            Ok(Some(format!(
                "{}/{}",
                self.session_id,
                path_to_str(relative)?
            )))
        }
    }

    pub(crate) fn filter_active_only(&self) -> bool {
        self.filter_active_only
    }

    pub(crate) fn toggle_filter(&mut self) {
        self.filter_active_only = !self.filter_active_only;
        self.rebuild_visible();
    }

    pub(crate) fn full_refresh(&mut self) {
        self.arena[0].children.clear();
        self.arena.truncate(1);
        self.tool_call_idx.clear();
        self.conversation_idx.clear();
        self.subagent_tc_idx.clear();
        self.dir_to_node.clear();
        self.dir_to_node.insert(self.session_dir.clone(), 0);
        let root_display = self.session_dir.join("display.jsonl");
        self.file_trackers.retain(|path, _| *path == root_display);
        if let Some(tracker) = self.file_trackers.get_mut(&root_display) {
            tracker.offset = 0;
            tracker.line_buffer.clear();
            tracker.owner_node = 0;
        }
        self.discover_subagent_dirs(&self.session_dir.clone(), 0, 1);
        self.read_all_files();
        self.rebuild_visible();
    }

    fn discover_subagent_dirs(&mut self, dir: &Path, parent_node: usize, depth: usize) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(?dir, %error, "Failed to list subagent directories");
                }
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(?dir, %error, "Failed to read directory entry");
                    continue;
                }
            };
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                tracing::warn!(?path, "Directory name is not valid UTF-8; entry omitted");
                continue;
            };
            let Some(conversation_id) = name.strip_prefix("subagent-") else {
                continue;
            };
            let conversation_id = conversation_id.to_string();

            if !self.dir_to_node.contains_key(&path) {
                let node_idx = if let Some(&idx) = self.conversation_idx.get(&conversation_id) {
                    idx
                } else {
                    let idx = self.arena.len();
                    self.arena.push(TreeNode {
                        kind: NodeType::SubAgent {
                            conversation_id: conversation_id.clone(),
                            description: String::new(),
                            status: NodeStatus::Running,
                            input_tokens: 0,
                            output_tokens: 0,
                        },
                        depth,
                        children: Vec::new(),
                        collapsed: false,
                    });
                    self.arena[parent_node].children.push(idx);
                    self.conversation_idx.insert(conversation_id.clone(), idx);
                    idx
                };
                self.dir_to_node.insert(path.clone(), node_idx);
                self.file_trackers
                    .entry(path.join("display.jsonl"))
                    .or_insert_with(|| FileTracker {
                        offset: 0,
                        line_buffer: Vec::new(),
                        owner_node: node_idx,
                    });
            }
            let node_idx = self.dir_to_node[&path];
            self.discover_subagent_dirs(&path, node_idx, depth + 1);
        }
    }

    fn read_all_files(&mut self) {
        let paths: Vec<PathBuf> = self.file_trackers.keys().cloned().collect();
        for path in paths {
            self.read_file(&path);
        }
    }

    pub(crate) fn read_file(&mut self, path: &PathBuf) {
        let (offset, owner_node, mut line_buffer) = match self.file_trackers.get(path) {
            Some(tracker) => (
                tracker.offset,
                tracker.owner_node,
                tracker.line_buffer.clone(),
            ),
            None => return,
        };
        let file_size = match fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(?path, %error, "Failed to read JSONL metadata");
                }
                return;
            }
        };
        if file_size <= offset {
            return;
        }
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(?path, %error, "Failed to open JSONL file");
                }
                return;
            }
        };
        if let Err(error) = file.seek(SeekFrom::Start(offset)) {
            tracing::warn!(?path, %error, "Failed to seek in JSONL file");
            return;
        }
        let mut new_bytes = Vec::new();
        if let Err(error) = file.read_to_end(&mut new_bytes) {
            tracing::warn!(?path, %error, "Failed to read JSONL file");
            return;
        }
        let lines = split_lines(&mut line_buffer, &new_bytes);
        let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
        for line in &lines {
            let line_text = match std::str::from_utf8(line) {
                Ok(text) => text,
                Err(error) => {
                    tracing::warn!(?path, offset, %error, "Skipping JSONL line with invalid UTF-8");
                    continue;
                }
            };
            let line = line_text.trim();
            if line.is_empty()
                || !tcode_runtime::display_scan::line_mentions_any(
                    line,
                    tcode_runtime::display_scan::TREE_MARKERS,
                )
            {
                continue;
            }
            // Resumed sessions can contain both wire formats in one file.
            match serde_json::from_str::<BroadcastMessage>(line) {
                Ok(envelope) => self.process_event(&dir, owner_node, &envelope.msg),
                Err(_) => match serde_json::from_str::<Message>(line) {
                    Ok(message) => self.process_event(&dir, owner_node, &message),
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            line = %line.chars().take(80).collect::<String>(),
                            "Failed to parse JSONL line"
                        );
                    }
                },
            }
        }
        if let Some(tracker) = self.file_trackers.get_mut(path) {
            tracker.offset = offset + new_bytes.len() as u64;
            tracker.line_buffer = line_buffer;
        }
    }

    pub(crate) fn incremental_update(&mut self) {
        self.discover_subagent_dirs(&self.session_dir.clone(), 0, 1);
        self.read_all_files();
        self.rebuild_visible();
    }

    fn process_event(&mut self, dir: &Path, owner_node: usize, message: &Message) {
        match message {
            Message::AssistantMessageEnd {
                end_status:
                    end_status @ (MessageEndStatus::Cancelled
                    | MessageEndStatus::Failed
                    | MessageEndStatus::Timeout),
                ..
            } => {
                let children = self.arena[owner_node].children.clone();
                for child in children {
                    match &mut self.arena[child].kind {
                        NodeType::ToolCall { status, .. } | NodeType::SubAgent { status, .. }
                            if *status == NodeStatus::Generating =>
                        {
                            *status = NodeStatus::from_end_status(end_status);
                        }
                        _ => {}
                    }
                }
            }
            Message::AssistantToolCallStart {
                tool_call_id,
                tool_name,
                ..
            } => {
                if self.tool_call_idx.contains_key(tool_call_id) {
                    return;
                }
                let depth = self.arena[owner_node].depth + 1;
                let node_idx = self.arena.len();
                self.arena.push(TreeNode {
                    kind: NodeType::ToolCall {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        tool_args: String::new(),
                        status: NodeStatus::Generating,
                        input_tokens: 0,
                        output_tokens: 0,
                    },
                    depth,
                    children: Vec::new(),
                    collapsed: false,
                });
                self.arena[owner_node].children.push(node_idx);
                self.tool_call_idx.insert(tool_call_id.clone(), node_idx);
            }
            Message::ToolMessageStart {
                tool_call_id,
                tool_name,
                tool_args,
                ..
            } => {
                if let Some(&idx) = self.tool_call_idx.get(tool_call_id) {
                    if let NodeType::ToolCall {
                        status,
                        tool_args: existing_args,
                        ..
                    } = &mut self.arena[idx].kind
                    {
                        *status = NodeStatus::Running;
                        if existing_args.is_empty() && !tool_args.is_empty() {
                            *existing_args = tool_args.clone();
                        }
                    }
                    return;
                }
                let depth = self.arena[owner_node].depth + 1;
                let node_idx = self.arena.len();
                self.arena.push(TreeNode {
                    kind: NodeType::ToolCall {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        tool_args: tool_args.clone(),
                        status: NodeStatus::Running,
                        input_tokens: 0,
                        output_tokens: 0,
                    },
                    depth,
                    children: Vec::new(),
                    collapsed: false,
                });
                self.arena[owner_node].children.push(node_idx);
                self.tool_call_idx.insert(tool_call_id.clone(), node_idx);
            }
            Message::ToolMessageEnd {
                tool_call_id,
                end_status,
                input_tokens,
                output_tokens,
                ..
            } => {
                if let Some(&idx) = self.tool_call_idx.get(tool_call_id)
                    && let NodeType::ToolCall {
                        status,
                        input_tokens: input,
                        output_tokens: output,
                        ..
                    } = &mut self.arena[idx].kind
                {
                    *status = NodeStatus::from_end_status(end_status);
                    *input = *input_tokens;
                    *output = *output_tokens;
                }
            }
            Message::SubAgentStart {
                tool_call_id,
                conversation_id,
                description,
                ..
            } => {
                if let Some(idx) = self.subagent_tc_idx.remove(tool_call_id) {
                    // Directory discovery can create a second node before the
                    // start event supplies the placeholder's conversation ID.
                    if let Some(&duplicate) = self.conversation_idx.get(conversation_id)
                        && duplicate != idx
                    {
                        for node in &mut self.arena {
                            node.children.retain(|&child| child != duplicate);
                        }
                        for tracker in self.file_trackers.values_mut() {
                            if tracker.owner_node == duplicate {
                                tracker.owner_node = idx;
                            }
                        }
                        for node_idx in self.dir_to_node.values_mut() {
                            if *node_idx == duplicate {
                                *node_idx = idx;
                            }
                        }
                        let children = std::mem::take(&mut self.arena[duplicate].children);
                        self.arena[idx].children.extend(children);
                    }
                    if let NodeType::SubAgent {
                        description: existing_description,
                        conversation_id: existing_id,
                        status,
                        ..
                    } = &mut self.arena[idx].kind
                    {
                        *existing_description = description.clone();
                        *existing_id = conversation_id.clone();
                        *status = NodeStatus::Running;
                    }
                    self.conversation_idx.insert(conversation_id.clone(), idx);
                    let subagent_dir = dir.join(format!("subagent-{conversation_id}"));
                    if subagent_dir.is_dir() {
                        self.dir_to_node.insert(subagent_dir.clone(), idx);
                        self.file_trackers
                            .entry(subagent_dir.join("display.jsonl"))
                            .and_modify(|tracker| tracker.owner_node = idx)
                            .or_insert_with(|| FileTracker {
                                offset: 0,
                                line_buffer: Vec::new(),
                                owner_node: idx,
                            });
                    }
                } else if let Some(&idx) = self.conversation_idx.get(conversation_id) {
                    if let NodeType::SubAgent {
                        description: existing_description,
                        status,
                        ..
                    } = &mut self.arena[idx].kind
                    {
                        *existing_description = description.clone();
                        *status = NodeStatus::Running;
                    }
                } else {
                    let depth = self.arena[owner_node].depth + 1;
                    let node_idx = self.arena.len();
                    self.arena.push(TreeNode {
                        kind: NodeType::SubAgent {
                            conversation_id: conversation_id.clone(),
                            description: description.clone(),
                            status: NodeStatus::Running,
                            input_tokens: 0,
                            output_tokens: 0,
                        },
                        depth,
                        children: Vec::new(),
                        collapsed: false,
                    });
                    self.arena[owner_node].children.push(node_idx);
                    self.conversation_idx
                        .insert(conversation_id.clone(), node_idx);
                    let subagent_dir = dir.join(format!("subagent-{conversation_id}"));
                    if subagent_dir.is_dir() {
                        self.dir_to_node.insert(subagent_dir.clone(), node_idx);
                        self.file_trackers
                            .entry(subagent_dir.join("display.jsonl"))
                            .or_insert_with(|| FileTracker {
                                offset: 0,
                                line_buffer: Vec::new(),
                                owner_node: node_idx,
                            });
                    }
                }
            }
            Message::SubAgentEnd {
                conversation_id,
                end_status,
                input_tokens,
                output_tokens,
                ..
            } => {
                if let Some(&idx) = self.conversation_idx.get(conversation_id)
                    && let NodeType::SubAgent {
                        status,
                        input_tokens: input,
                        output_tokens: output,
                        ..
                    } = &mut self.arena[idx].kind
                {
                    *status = NodeStatus::from_subagent_end_status(end_status);
                    *input = *input_tokens;
                    *output = *output_tokens;
                }
            }
            Message::SubAgentTurnEnd {
                conversation_id,
                end_status,
                input_tokens,
                output_tokens,
                ..
            } => {
                if let Some(&idx) = self.conversation_idx.get(conversation_id)
                    && let NodeType::SubAgent {
                        status,
                        input_tokens: input,
                        output_tokens: output,
                        ..
                    } = &mut self.arena[idx].kind
                {
                    *status = match end_status {
                        MessageEndStatus::Cancelled => NodeStatus::Cancelled,
                        _ => NodeStatus::Idle,
                    };
                    *input = *input_tokens;
                    *output = *output_tokens;
                }
            }
            Message::SubAgentContinue {
                conversation_id, ..
            } => {
                if let Some(&idx) = self.conversation_idx.get(conversation_id)
                    && let NodeType::SubAgent { status, .. } = &mut self.arena[idx].kind
                {
                    *status = NodeStatus::Running;
                }
            }
            Message::ToolRequestPermission { tool_call_id, .. } => {
                if let Some(&idx) = self.tool_call_idx.get(tool_call_id)
                    && let NodeType::ToolCall { status, .. } = &mut self.arena[idx].kind
                {
                    *status = NodeStatus::Permission;
                }
            }
            Message::ToolPermissionApproved { tool_call_id, .. } => {
                if let Some(&idx) = self.tool_call_idx.get(tool_call_id)
                    && let NodeType::ToolCall { status, .. } = &mut self.arena[idx].kind
                {
                    *status = NodeStatus::Running;
                }
            }
            Message::SubAgentWaitingPermission {
                conversation_id, ..
            } => {
                if let Some(&idx) = self.conversation_idx.get(conversation_id)
                    && let NodeType::SubAgent { status, .. } = &mut self.arena[idx].kind
                    && !status.is_terminal()
                {
                    *status = NodeStatus::Permission;
                }
            }
            Message::SubAgentPermissionApproved {
                conversation_id, ..
            }
            | Message::SubAgentPermissionDenied {
                conversation_id, ..
            } => {
                if let Some(&idx) = self.conversation_idx.get(conversation_id)
                    && let NodeType::SubAgent { status, .. } = &mut self.arena[idx].kind
                    && matches!(status, NodeStatus::Permission)
                {
                    *status = NodeStatus::Running;
                }
            }
            Message::SubAgentInputStart {
                tool_call_id,
                tool_name,
                ..
            } if tool_name == "subagent" => {
                let depth = self.arena[owner_node].depth + 1;
                let node_idx = self.arena.len();
                self.arena.push(TreeNode {
                    kind: NodeType::SubAgent {
                        conversation_id: String::new(),
                        description: String::new(),
                        status: NodeStatus::Generating,
                        input_tokens: 0,
                        output_tokens: 0,
                    },
                    depth,
                    children: Vec::new(),
                    collapsed: false,
                });
                self.arena[owner_node].children.push(node_idx);
                self.subagent_tc_idx.insert(tool_call_id.clone(), node_idx);
            }
            _ => {}
        }
    }

    pub(crate) fn running_subagent_tree(&self) -> Vec<SubagentSnapshot> {
        let mut snapshots = Vec::new();
        self.collect_running_subagents(0, &mut snapshots);
        snapshots
    }

    fn collect_running_subagents(&self, idx: usize, snapshots: &mut Vec<SubagentSnapshot>) {
        let node = &self.arena[idx];
        let mut children = Vec::new();
        for &child in &node.children {
            self.collect_running_subagents(child, &mut children);
        }
        if let NodeType::SubAgent {
            conversation_id,
            description,
            status,
            ..
        } = &node.kind
        {
            if status.is_running() || !children.is_empty() {
                snapshots.push(SubagentSnapshot {
                    conversation_id: conversation_id.clone(),
                    description: description.clone(),
                    status: status.clone(),
                    children,
                });
            }
        } else {
            snapshots.extend(children);
        }
    }

    pub(crate) fn pending_approval_count(&self) -> usize {
        self.pending_approvals_at(0)
    }

    fn pending_approvals_at(&self, idx: usize) -> usize {
        let node = &self.arena[idx];
        if matches!(node.kind.status(), Some(NodeStatus::Permission)) {
            return 1;
        }
        node.children
            .iter()
            .map(|&child| self.pending_approvals_at(child))
            .sum()
    }

    pub(crate) fn has_running_root_tool(&self) -> bool {
        self.arena[0].children.iter().any(|&idx| {
            matches!(&self.arena[idx].kind, NodeType::ToolCall { status, .. } if status.is_running())
        })
    }

    pub(crate) fn has_running_subagent(&self) -> bool {
        self.has_running_subagent_at(0)
    }

    fn has_running_subagent_at(&self, idx: usize) -> bool {
        let node = &self.arena[idx];
        matches!(&node.kind, NodeType::SubAgent { status, .. } if status.is_running())
            || node
                .children
                .iter()
                .any(|&child| self.has_running_subagent_at(child))
    }

    fn is_running(&self, idx: usize) -> bool {
        self.arena[idx]
            .kind
            .status()
            .is_some_and(NodeStatus::is_running)
    }

    fn sorted_children(&self, children: &[usize]) -> Vec<usize> {
        let mut sorted = children.to_vec();
        sorted.sort_by_key(|&idx| (!self.is_running(idx), std::cmp::Reverse(idx)));
        sorted
    }

    fn dfs_collect(&mut self, idx: usize) {
        if self.filter_active_only && !self.has_active_descendant(idx) {
            return;
        }
        self.visible.push(idx);
        if !self.arena[idx].collapsed {
            for child in self.sorted_children(&self.arena[idx].children) {
                self.dfs_collect(child);
            }
        }
    }

    fn has_active_descendant(&self, idx: usize) -> bool {
        let node = &self.arena[idx];
        matches!(node.kind, NodeType::Root { .. })
            || self.is_running(idx)
            || node
                .children
                .iter()
                .any(|&child| self.has_active_descendant(child))
    }
}

impl TreeNav for TreeState {
    fn node_children(&self, idx: usize) -> &[usize] {
        &self.arena[idx].children
    }

    fn node_collapsed(&self, idx: usize) -> bool {
        self.arena[idx].collapsed
    }

    fn set_node_collapsed(&mut self, idx: usize, collapsed: bool) {
        self.arena[idx].collapsed = collapsed;
    }

    fn visible(&self) -> &[usize] {
        &self.visible
    }

    fn selected(&self) -> usize {
        self.selected
    }

    fn set_selected(&mut self, idx: usize) {
        self.selected = idx;
    }

    fn rebuild_visible(&mut self) {
        self.visible.clear();
        if self.arena.is_empty() {
            return;
        }
        for child in self.sorted_children(&self.arena[0].children) {
            self.dfs_collect(child);
        }
        self.clamp_selection();
    }
}

pub(crate) fn watch_session(
    session_dir: &Path,
    callback: impl FnMut(notify::Result<notify::Event>) + Send + 'static,
) -> notify::Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(callback)?;
    watcher.watch(session_dir, RecursiveMode::Recursive)?;
    Ok(watcher)
}
