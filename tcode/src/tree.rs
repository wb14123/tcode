use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use tcode_encoding::{non_utf8_output_message, path_to_str};

use crate::session::Session;
use crate::subagent_tree::{NodeStatus, NodeType, TreeState, watch_session};
use crate::tree_nav::TreeNav;

impl NodeStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Generating => "generating",
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Succeeded => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Permission => "permission",
            Self::Denied => "denied",
        }
    }

    fn color(&self) -> Color {
        match self {
            Self::Generating | Self::Running => Color::Yellow,
            Self::Idle => Color::DarkGray,
            Self::Succeeded => Color::Green,
            Self::Failed | Self::Cancelled | Self::Denied => Color::Red,
            Self::Permission => Color::LightYellow,
        }
    }
}

struct TreeUi {
    tree: TreeState,
    status_message: Option<String>,
}

impl TreeUi {
    fn cancel_selected(&mut self) {
        let idx = match self.tree.visible().get(self.tree.selected()) {
            Some(&idx) => idx,
            None => return,
        };
        let node = &self.tree.nodes()[idx];
        let exe = match resolve_exe() {
            Ok(exe) => exe,
            Err(error) => {
                tracing::error!("{}", error);
                self.status_message = Some(error);
                return;
            }
        };
        let args: Vec<String> = match &node.kind {
            NodeType::SubAgent {
                conversation_id,
                status,
                ..
            } => {
                if matches!(status, NodeStatus::Running | NodeStatus::Idle) {
                    vec![
                        format!("--session={}", self.tree.session_id()),
                        "cancel-conversation".to_string(),
                        conversation_id.clone(),
                    ]
                } else {
                    return;
                }
            }
            NodeType::ToolCall {
                tool_call_id,
                status,
                ..
            } => {
                if matches!(status, NodeStatus::Running) {
                    vec![
                        format!("--session={}", self.tree.session_id()),
                        "cancel-tool".to_string(),
                        tool_call_id.clone(),
                    ]
                } else {
                    return;
                }
            }
            _ => return,
        };
        match std::process::Command::new(&exe).args(&args).output() {
            Ok(output) if !output.status.success() => {
                let stderr = match std::str::from_utf8(&output.stderr) {
                    Ok(text) => text.trim().to_string(),
                    Err(error) => {
                        tracing::warn!(
                            "cancel command stderr is not valid UTF-8 (first invalid byte at offset {}); using error message instead",
                            error.valid_up_to()
                        );
                        non_utf8_output_message("command output", &error)
                    }
                };
                tracing::error!("Cancel command failed: {}", stderr);
                self.status_message = Some(format!("Cancel failed: {}", stderr));
            }
            Err(error) => {
                tracing::error!("Failed to run cancel command: {}", error);
                self.status_message = Some(format!("Cancel failed: {}", error));
            }
            _ => self.status_message = None,
        }
    }

    fn parent_session(&self, idx: usize) -> Result<String, String> {
        let parent_idx = self
            .tree
            .nodes()
            .iter()
            .position(|node| node.children.contains(&idx))
            .unwrap_or(0);
        match self
            .tree
            .node_session(parent_idx)
            .map_err(|error| error.to_string())?
        {
            Some(session) => Ok(session),
            None => {
                if parent_idx != 0 {
                    tracing::warn!(
                        parent_idx,
                        node_idx = idx,
                        "No session directory for non-root parent; falling back to root session"
                    );
                }
                Ok(self.tree.session_id().to_string())
            }
        }
    }

    fn open_detail(&mut self) {
        let idx = match self.tree.visible().get(self.tree.selected()) {
            Some(&idx) => idx,
            None => return,
        };
        // A placeholder has no conversation directory until SubAgentStart.
        if let NodeType::SubAgent {
            conversation_id, ..
        } = &self.tree.nodes()[idx].kind
            && conversation_id.is_empty()
        {
            self.status_message =
                Some("Subagent still generating — not ready to open yet".to_string());
            return;
        }
        let node = &self.tree.nodes()[idx];
        let exe = match resolve_exe() {
            Ok(exe) => exe,
            Err(error) => {
                tracing::error!("{}", error);
                self.status_message = Some(error);
                return;
            }
        };
        let parent_session = match self.parent_session(idx) {
            Ok(session) => session,
            Err(error) => {
                tracing::error!("Failed to resolve parent session: {}", error);
                self.status_message = Some(format!("Open failed: {}", error));
                return;
            }
        };
        let args: Vec<String> = match &node.kind {
            NodeType::ToolCall { tool_call_id, .. } => vec![
                format!("--session={}", parent_session),
                "open-tool-call".to_string(),
                tool_call_id.clone(),
            ],
            NodeType::SubAgent {
                conversation_id, ..
            } => vec![
                format!("--session={}", parent_session),
                "open-subagent".to_string(),
                conversation_id.clone(),
            ],
            NodeType::Root { .. } => return,
        };
        match std::process::Command::new(&exe).args(&args).output() {
            Ok(output) if !output.status.success() => {
                let stderr = match std::str::from_utf8(&output.stderr) {
                    Ok(text) => text.trim().to_string(),
                    Err(error) => {
                        tracing::warn!(
                            "open detail stderr is not valid UTF-8 (first invalid byte at offset {}); using error message instead",
                            error.valid_up_to()
                        );
                        non_utf8_output_message("command output", &error)
                    }
                };
                tracing::error!("Failed to open detail view: {}", stderr);
                self.status_message = Some(format!("Open failed: {}", stderr));
            }
            Err(error) => {
                tracing::error!("Failed to run open detail command: {}", error);
                self.status_message = Some(format!("Open failed: {}", error));
            }
            _ => self.status_message = None,
        }
    }
}

fn resolve_exe() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("Failed to determine current executable: {}", error))?;
    let exe_str = path_to_str(&exe)
        .map_err(|error| format!("Failed to determine current executable: {}", error))?
        .to_string();

    // Linux appends this suffix when the running binary has been replaced.
    if exe_str.ends_with(" (deleted)") {
        let stripped = &exe_str[..exe_str.len() - " (deleted)".len()];
        if Path::new(stripped).exists() {
            return Ok(stripped.to_string());
        }
        return Err(format!(
            "Executable was replaced and original not found: {}",
            stripped
        ));
    }
    if !exe.exists() {
        return Err(format!("Executable not found: {}", exe_str));
    }
    Ok(exe_str)
}

fn render_tree(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ui: &TreeUi,
    list_state: &mut ListState,
) -> Result<()> {
    let state = &ui.tree;
    terminal.draw(|f| {
        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(f.area());

        let title = if let Some(ref message) = ui.status_message {
            Line::from(vec![
                Span::styled(
                    format!(" Tree: {} ", state.session_id()),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("| {} ", message),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
            ])
        } else {
            Line::from(vec![
                Span::styled(
                    format!(" Tree: {} ", state.session_id()),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("({} nodes) ", state.nodes().len().saturating_sub(1)),
                    Style::default().fg(Color::DarkGray),
                ),
                if state.filter_active_only() {
                    Span::styled("[showing: running] ", Style::default().fg(Color::Yellow))
                } else {
                    Span::styled("[showing: all] ", Style::default().fg(Color::DarkGray))
                },
            ])
        };
        f.render_widget(Paragraph::new(title), chunks[0]);

        let items: Vec<ListItem> = state
            .visible()
            .iter()
            .map(|&node_idx| render_node_line(state, node_idx, f.area().width as usize))
            .collect();
        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL))
            .highlight_style(
                Style::default()
                    .add_modifier(Modifier::BOLD)
                    .add_modifier(Modifier::REVERSED),
            );
        f.render_stateful_widget(list, chunks[1], list_state);

        let help = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(" j/↓", Style::default().fg(Color::Yellow)),
                Span::raw(" down  "),
                Span::styled("k/↑", Style::default().fg(Color::Yellow)),
                Span::raw(" up  "),
                Span::styled("Space", Style::default().fg(Color::Yellow)),
                Span::raw(" toggle  "),
                Span::styled("Enter/o", Style::default().fg(Color::Yellow)),
                Span::raw(" open  "),
            ]),
            Line::from(vec![
                Span::styled(" C-k", Style::default().fg(Color::Yellow)),
                Span::raw(" cancel  "),
                Span::styled("f", Style::default().fg(Color::Yellow)),
                Span::raw(" running/all  "),
                Span::styled("q", Style::default().fg(Color::Yellow)),
                Span::raw(" quit"),
            ]),
        ]);
        f.render_widget(help, chunks[2]);
    })?;
    Ok(())
}

fn summarize_tool_args(args: &str) -> String {
    let obj: serde_json::Value = match serde_json::from_str(args) {
        Ok(value) => value,
        Err(_) => return String::new(),
    };
    let map = match obj.as_object() {
        Some(map) => map,
        None => return String::new(),
    };
    for key in &["command", "file_path", "pattern", "query", "url", "prompt"] {
        if let Some(value) = map.get(*key)
            && let Some(text) = value.as_str()
        {
            return text.to_string();
        }
    }
    let parts: Vec<String> = map
        .iter()
        .map(|(key, value)| {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            format!("{}={}", key, text)
        })
        .collect();
    parts.join(" ")
}

fn render_node_line(state: &TreeState, node_idx: usize, width: usize) -> ListItem<'static> {
    let node = &state.nodes()[node_idx];
    let depth = node.depth;
    let indent = if depth > 1 {
        "│  ".repeat(depth - 1)
    } else {
        String::new()
    };
    let connector = if depth > 0 {
        let is_last = is_last_visible_sibling(state, node_idx);
        if is_last { "└─ " } else { "├─ " }
    } else {
        ""
    };

    let (label, status_span, tokens_span, collapse_indicator) = match &node.kind {
        NodeType::Root { session_id } => (
            format!("Root: {}", session_id),
            Span::raw(""),
            Span::raw(""),
            String::new(),
        ),
        NodeType::ToolCall {
            tool_name,
            tool_args,
            status,
            input_tokens,
            output_tokens,
            ..
        } => {
            let tokens = if *input_tokens > 0 || *output_tokens > 0 {
                Span::styled(
                    format!(" [{}/{}]", input_tokens, output_tokens),
                    Style::default().fg(Color::DarkGray),
                )
            } else {
                Span::raw("")
            };
            let args_summary = summarize_tool_args(tool_args);
            let label = if args_summary.is_empty() {
                format!("[tool] {}", tool_name)
            } else {
                format!("[tool] {} {}", tool_name, args_summary)
            };
            (
                label,
                Span::styled(
                    status.label().to_string(),
                    Style::default().fg(status.color()),
                ),
                tokens,
                String::new(),
            )
        }
        NodeType::SubAgent {
            description,
            status,
            input_tokens,
            output_tokens,
            ..
        } => {
            let tokens = if *input_tokens > 0 || *output_tokens > 0 {
                Span::styled(
                    format!(" [{}/{}]", input_tokens, output_tokens),
                    Style::default().fg(Color::DarkGray),
                )
            } else {
                Span::raw("")
            };
            let collapse = if !node.children.is_empty() {
                if node.collapsed {
                    " [+]".to_string()
                } else {
                    " [-]".to_string()
                }
            } else {
                String::new()
            };
            (
                format!("[agent] {}", description),
                Span::styled(
                    status.label().to_string(),
                    Style::default().fg(status.color()),
                ),
                tokens,
                collapse,
            )
        }
    };

    let prefix = format!("{}{}", indent, connector);
    let status_text = format!("{}", status_span.content);
    let tokens_text = format!("{}", tokens_span.content);
    let right_len = status_text.len() + tokens_text.len();
    let collapse_len = collapse_indicator.len();
    // Reserve two borders and one space between the label and status.
    let fixed_overhead = prefix.len() + collapse_len + right_len + 3;
    let max_label_width = width.saturating_sub(fixed_overhead);
    let label = if label.len() > max_label_width && max_label_width > 3 {
        let boundary = label.floor_char_boundary(max_label_width - 3);
        format!("{}...", &label[..boundary])
    } else {
        label
    };
    let total_left = format!("{}{}{}", prefix, label, collapse_indicator).len();
    let padding = if width > total_left + right_len + 2 {
        " ".repeat(width - total_left - right_len - 2)
    } else {
        " ".to_string()
    };
    let type_color = match &node.kind {
        NodeType::Root { .. } => Color::Cyan,
        NodeType::ToolCall { .. } => Color::LightBlue,
        NodeType::SubAgent { .. } => Color::LightCyan,
    };
    ListItem::new(Line::from(vec![
        Span::styled(prefix, Style::default().fg(Color::DarkGray)),
        Span::styled(label, Style::default().fg(type_color)),
        Span::styled(collapse_indicator, Style::default().fg(Color::DarkGray)),
        Span::raw(padding),
        status_span,
        tokens_span,
    ]))
}

fn is_last_visible_sibling(state: &TreeState, node_idx: usize) -> bool {
    for node in state.nodes() {
        if node.children.contains(&node_idx) {
            return node.children.last() == Some(&node_idx);
        }
    }
    true
}

/// Run the interactive tree view for a session.
pub fn run_tree(session: Session) -> Result<()> {
    let session_dir = session.session_dir().clone();
    let session_id = session_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown")
        .to_string();
    let socket_path = session.socket_path();

    let (fs_tx, fs_rx) = mpsc::channel();
    let _watcher = if session_dir.exists() {
        Some(watch_session(&session_dir, move |result| match result {
            Ok(event) => {
                if fs_tx.send(event).is_err() {
                    tracing::debug!("fs watcher channel closed");
                }
            }
            Err(error) => tracing::warn!(%error, "Session file watcher failed"),
        })?)
    } else {
        None
    };

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut ui = TreeUi {
        tree: TreeState::new(session_dir, session_id),
        status_message: None,
    };
    ui.tree.full_refresh();
    let mut list_state = ListState::default();
    if !ui.tree.visible().is_empty() {
        list_state.select(Some(0));
    }

    loop {
        let mut fs_changed = false;
        while let Ok(_event) = fs_rx.try_recv() {
            fs_changed = true;
        }
        if fs_changed {
            ui.tree.incremental_update();
        }
        ui.tree.sync_list_state(&mut list_state);
        render_tree(&mut terminal, &ui, &mut list_state)?;

        if event::poll(Duration::from_millis(200))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            ui.status_message = None;
            if key.code == KeyCode::Char('k') && key.modifiers.contains(KeyModifiers::CONTROL) {
                ui.cancel_selected();
            } else if key.code == KeyCode::Char('p')
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                crate::permission_ui::approve_all_pending(ui.tree.session_id(), &socket_path);
            } else {
                match key.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Down | KeyCode::Char('j') => ui.tree.move_down(),
                    KeyCode::Up | KeyCode::Char('k') => ui.tree.move_up(),
                    KeyCode::Char(' ') => ui.tree.toggle_collapse(),
                    KeyCode::Enter | KeyCode::Char('o') => ui.open_detail(),
                    KeyCode::Char('f') => ui.tree.toggle_filter(),
                    _ => {}
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    Ok(())
}
