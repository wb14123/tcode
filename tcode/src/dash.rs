use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, IsTerminal};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::CellWidth;
use ratatui::crossterm::event::{
    self, Event as TerminalEvent, KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};
use serde::{Deserialize, Serialize};
use tcode_runtime::session::{SessionMeta, read_session_meta, validate_session_id};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};

use crate::hscroll::slice_line;
use crate::subagent_tree::{NodeStatus, SubagentSnapshot, TreeState, watch_session};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct TmuxTarget {
    pub socket_path: String,
    pub server_pid: u32,
    pub pane_id: String,
    pub window_id: String,
    pub window_name: String,
    pub tmux_session_name: String,
    pub updated_at_ms: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct TmuxServer {
    pub socket_path: String,
    pub server_pid: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct TmuxPane {
    pub pane_id: String,
    pub window_id: String,
    pub tmux_session_name: String,
}

fn valid_tmux_id(value: &str, prefix: char) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(crate) fn parse_tmux_environment(value: &str) -> Result<TmuxServer> {
    let mut fields = value.splitn(3, ',');
    let socket_path = fields.next().filter(|path| !path.is_empty());
    let server_pid = fields.next().context("TMUX is missing the server PID")?;
    ensure!(fields.next().is_some(), "TMUX is missing the session ID");
    let server_pid = server_pid
        .parse::<u32>()
        .context("TMUX has an invalid server PID")?;
    ensure!(server_pid > 0, "TMUX has an invalid server PID");
    Ok(TmuxServer {
        socket_path: socket_path
            .context("TMUX is missing the socket path")?
            .to_string(),
        server_pid,
    })
}

pub(crate) fn parse_tmux_pane(value: &str) -> Result<TmuxPane> {
    let value = value.strip_suffix('\n').unwrap_or(value);
    let mut fields = value.splitn(3, ' ');
    let pane_id = fields.next().unwrap_or_default();
    let window_id = fields
        .next()
        .context("tmux reply is missing the window ID")?;
    let tmux_session_name = fields
        .next()
        .filter(|name| !name.is_empty() && !name.contains(['\r', '\n']))
        .context("tmux reply has an invalid session name")?;
    ensure!(
        valid_tmux_id(pane_id, '%'),
        "tmux reply has an invalid pane ID"
    );
    ensure!(
        valid_tmux_id(window_id, '@'),
        "tmux reply has an invalid window ID"
    );
    Ok(TmuxPane {
        pane_id: pane_id.to_string(),
        window_id: window_id.to_string(),
        tmux_session_name: tmux_session_name.to_string(),
    })
}

fn parse_tmux_target(bytes: &[u8]) -> Result<TmuxTarget> {
    let target: TmuxTarget = serde_json::from_slice(bytes).context("Invalid tmux target JSON")?;
    ensure!(
        !target.socket_path.is_empty(),
        "tmux target has no socket path"
    );
    ensure!(
        target.server_pid > 0,
        "tmux target has an invalid server PID"
    );
    ensure!(
        valid_tmux_id(&target.pane_id, '%'),
        "tmux target has an invalid pane ID"
    );
    ensure!(
        valid_tmux_id(&target.window_id, '@'),
        "tmux target has an invalid window ID"
    );
    ensure!(
        !target.tmux_session_name.is_empty(),
        "tmux target has no session name"
    );
    Ok(target)
}

pub(crate) fn read_tmux_target(session_dir: &Path) -> Result<Option<TmuxTarget>> {
    let path = session_dir.join("tmux.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Failed to read {path:?}")),
    };
    match parse_tmux_target(&bytes) {
        Ok(target) => Ok(Some(target)),
        Err(error) => {
            tracing::warn!(?path, %error, "Invalid tmux target file");
            Ok(None)
        }
    }
}

fn tmux_output(args: &[&str]) -> Result<String> {
    let output = Command::new("tmux")
        .args(args)
        .output()
        .context("Failed to run tmux")?;
    if !output.status.success() {
        let stderr = String::from_utf8(output.stderr).context("tmux stderr is invalid UTF-8")?;
        bail!("tmux failed: {}", stderr.trim_end());
    }
    String::from_utf8(output.stdout).context("tmux output is invalid UTF-8")
}

pub(crate) fn write_tmux_target(session_dir: &Path, pane_id: &str) -> Result<()> {
    let tmux = std::env::var("TMUX").context("TMUX is missing or invalid UTF-8")?;
    write_tmux_target_with(session_dir, pane_id, &tmux, tmux_output)
}

pub(crate) fn write_tmux_target_with(
    session_dir: &Path,
    pane_id: &str,
    tmux: &str,
    mut query: impl FnMut(&[&str]) -> Result<String>,
) -> Result<()> {
    ensure!(valid_tmux_id(pane_id, '%'), "Invalid tmux pane ID");
    let server = parse_tmux_environment(tmux)?;
    let pane = parse_tmux_pane(&query(&[
        "display-message",
        "-p",
        "-t",
        pane_id,
        "#{pane_id} #{window_id} #{session_name}",
    ])?)?;
    ensure!(pane.pane_id == pane_id, "tmux returned a different pane ID");
    let window_name = query(&["display-message", "-p", "-t", pane_id, "#{window_name}"])?;
    let target = TmuxTarget {
        socket_path: server.socket_path,
        server_pid: server.server_pid,
        pane_id: pane.pane_id,
        window_id: pane.window_id,
        window_name: window_name
            .strip_suffix('\n')
            .unwrap_or(&window_name)
            .to_string(),
        tmux_session_name: pane.tmux_session_name,
        updated_at_ms: now_ms()?,
    };
    write_tmux_target_file(session_dir, &target)
}

pub(crate) fn update_tmux_target_name(
    session_dir: &Path,
    fallback_pane_id: &str,
    window_name: &str,
) -> Result<()> {
    update_tmux_target_name_with(
        session_dir,
        fallback_pane_id,
        window_name,
        write_tmux_target,
    )
}

pub(crate) fn update_tmux_target_name_with(
    session_dir: &Path,
    fallback_pane_id: &str,
    window_name: &str,
    write_new: impl FnOnce(&Path, &str) -> Result<()>,
) -> Result<()> {
    let Some(mut target) = read_tmux_target(session_dir)? else {
        return write_new(session_dir, fallback_pane_id);
    };
    target.window_name = window_name.to_string();
    target.updated_at_ms = now_ms()?;
    write_tmux_target_file(session_dir, &target)
}

fn now_ms() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before the Unix epoch")?
        .as_millis()
        .try_into()
        .context("Timestamp exceeds u64 milliseconds")
}

fn write_tmux_target_file(session_dir: &Path, target: &TmuxTarget) -> Result<()> {
    let path = session_dir.join("tmux.json");
    let temporary = session_dir.join("tmux.json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(target)?)
        .with_context(|| format!("Failed to write {temporary:?}"))?;
    if let Err(error) = fs::rename(&temporary, &path) {
        if let Err(cleanup_error) = fs::remove_file(&temporary) {
            tracing::warn!(path = ?temporary, %cleanup_error, "Failed to remove temporary tmux target file");
        }
        return Err(error).with_context(|| format!("Failed to replace {path:?}"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionState {
    Running,
    Ready,
    Approval,
    RateLimited,
    Dead,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SessionSnapshot {
    pub session_id: String,
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub description: String,
    pub created_at: u64,
    pub state: SessionState,
    pub pending_count: usize,
    pub tmux_target: Option<TmuxTarget>,
    pub subagents: Vec<SubagentSnapshot>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkerUpdate {
    pub snapshots: Vec<SessionSnapshot>,
    pub watch_warning: Option<String>,
}

pub(crate) fn derive_state(
    root_status: &str,
    pending_count: usize,
    root_tool_running: bool,
    subagent_running: bool,
) -> SessionState {
    let status = root_status.trim();
    if status == "Shutdown" {
        SessionState::Dead
    } else if pending_count > 0 {
        SessionState::Approval
    } else if status.starts_with("Rate limited") {
        SessionState::RateLimited
    } else if matches!(
        status,
        "" | "Thinking..." | "Streaming..." | "Generating media..."
    ) || root_tool_running
        || subagent_running
    {
        SessionState::Running
    } else {
        SessionState::Ready
    }
}

pub(crate) struct WorkerConfig {
    pub liveness_interval: Duration,
    pub failure_threshold: u8,
    pub coalescing_delay: Duration,
    pub watch_retry_interval: Duration,
    pub probe: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    #[cfg(test)]
    pub watch_error: Option<Arc<WatchErrorHook>>,
}

#[cfg(test)]
type WatchErrorHook = dyn Fn(&Path) -> Option<notify::Error> + Send + Sync;

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            liveness_interval: Duration::from_secs(2),
            failure_threshold: 2,
            coalescing_delay: Duration::from_millis(100),
            watch_retry_interval: Duration::from_secs(30),
            probe: Arc::new(|socket| UnixStream::connect(socket).is_ok()),
            #[cfg(test)]
            watch_error: None,
        }
    }
}

struct SessionRuntime {
    session_id: String,
    session_dir: PathBuf,
    tree: TreeState,
    meta: Option<SessionMeta>,
    created_at: u64,
    root_status: String,
    tmux_target: Option<TmuxTarget>,
    watcher: Option<RecommendedWatcher>,
    watch_id: u64,
    watch_limit: bool,
    link_mtime: Option<SystemTime>,
    probe_failures: u8,
    dirty: Option<Instant>,
}

impl SessionRuntime {
    fn refresh(&mut self, full: bool) {
        if full {
            self.tree.full_refresh();
        } else {
            self.tree.incremental_update();
        }
        self.meta = match read_session_meta(&self.session_dir) {
            Ok(meta) => meta,
            Err(error) => {
                tracing::warn!(session_id = %self.session_id, %error, "Failed to read session metadata");
                None
            }
        };
        self.root_status = match fs::read_to_string(self.session_dir.join("status.txt")) {
            Ok(status) => status,
            Err(error) => {
                tracing::warn!(session_id = %self.session_id, %error, "Failed to read session status; treating it as running");
                String::new()
            }
        };
        self.tmux_target = match read_tmux_target(&self.session_dir) {
            Ok(target) => target,
            Err(error) => {
                tracing::warn!(session_id = %self.session_id, %error, "Failed to read tmux target");
                None
            }
        };
        self.dirty = None;
    }

    fn state(&self) -> SessionState {
        derive_state(
            &self.root_status,
            self.tree.pending_approval_count(),
            self.tree.has_running_root_tool(),
            self.tree.has_running_subagent(),
        )
    }

    fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            session_id: self.session_id.clone(),
            name: self.meta.as_ref().and_then(|meta| meta.name.clone()),
            cwd: self.meta.as_ref().and_then(|meta| meta.cwd.clone()),
            description: self
                .meta
                .as_ref()
                .and_then(|meta| meta.description.clone())
                .unwrap_or_default(),
            created_at: self.created_at,
            state: self.state(),
            pending_count: self.tree.pending_approval_count(),
            tmux_target: self.tmux_target.clone(),
            subagents: self.tree.running_subagent_tree(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WatchSource {
    Live(u64),
    Session(String, u64),
}

pub(crate) struct WatchEvent {
    pub source: WatchSource,
    pub result: notify::Result<Event>,
}

pub(crate) fn relevant_session_event(event: &Event, session_dir: &Path) -> Result<bool> {
    if event.need_rescan() {
        return Ok(true);
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return Ok(false);
    }
    for path in &event.paths {
        let Ok(relative) = path.strip_prefix(session_dir) else {
            continue;
        };
        let relative = tcode_encoding::path_to_str(relative)?;
        if relative.split('/').any(|part| part == "media") {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if matches!(
            name,
            "display.jsonl" | "status.txt" | "session-meta.json" | "tmux.json"
        ) || (name.starts_with("subagent-")
            && matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(notify::event::ModifyKind::Name(_))
                    | EventKind::Any
                    | EventKind::Other
            ))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn watch_limit_error(error: &notify::Error) -> bool {
    matches!(error.kind, notify::ErrorKind::MaxFilesWatch)
}

fn log_watch_error(error: &notify::Error, source: &WatchSource, logged_limit: &AtomicBool) {
    let session_id = match source {
        WatchSource::Live(_) => None,
        WatchSource::Session(id, _) => Some(id.as_str()),
    };
    if watch_limit_error(error) && logged_limit.swap(true, Ordering::Relaxed) {
        tracing::debug!(?session_id, %error, "File watch limit reached");
    } else {
        tracing::warn!(?session_id, %error, "File watch failed");
    }
}

pub(crate) fn watch_warning(
    live_failure: Option<bool>,
    session_failures: usize,
    session_limit: bool,
) -> Option<String> {
    let mut warning = match (live_failure.is_some(), session_failures) {
        (false, 0) => return None,
        (true, 0) => "Watch unavailable. The dashboard may not discover all sessions.".to_string(),
        (false, count) => format!("Watch unavailable for {count} sessions. Their state may not update."),
        (true, _) => "Watch unavailable. The dashboard may not discover all sessions or update some sessions.".to_string(),
    };
    if live_failure == Some(true) || session_limit {
        if cfg!(target_os = "linux") {
            warning.push_str(" Raise fs.inotify.max_user_watches.");
        } else {
            warning.push_str(" Raise the OS file watch limit.");
        }
    }
    Some(warning)
}

pub(crate) fn remove_live_link(link: &Path, recorded_mtime: Option<SystemTime>) {
    let Some(recorded_mtime) = recorded_mtime else {
        return;
    };
    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(?link, %error, "Failed to inspect stale live link");
            return;
        }
    };
    match metadata.modified() {
        Ok(mtime) if metadata.is_symlink() && mtime == recorded_mtime => {
            if let Err(error) = fs::remove_file(link)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(?link, %error, "Failed to remove stale live link");
            }
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(?link, %error, "Failed to read live link modification time"),
    }
}

pub(crate) struct DashWorker {
    live_dir: PathBuf,
    config: WorkerConfig,
    live_watcher: Option<RecommendedWatcher>,
    live_watch_id: u64,
    next_watch_id: u64,
    live_failure: Option<bool>,
    sessions: HashMap<String, SessionRuntime>,
    events_tx: mpsc::Sender<WatchEvent>,
    events: mpsc::Receiver<WatchEvent>,
    overflow: Arc<AtomicBool>,
    logged_limit: Arc<AtomicBool>,
}

impl DashWorker {
    pub(crate) fn new(live_dir: PathBuf, config: WorkerConfig) -> Result<Self> {
        ensure!(
            !config.liveness_interval.is_zero(),
            "Liveness interval must be positive"
        );
        ensure!(
            !config.watch_retry_interval.is_zero(),
            "Watch retry interval must be positive"
        );
        ensure!(
            config.failure_threshold > 0,
            "Probe failure threshold must be positive"
        );
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&live_dir)
            .with_context(|| format!("Failed to create live session index {live_dir:?}"))?;
        let (events_tx, events) = mpsc::channel(1024);
        Ok(Self {
            live_dir,
            config,
            live_watcher: None,
            live_watch_id: 0,
            next_watch_id: 0,
            live_failure: None,
            sessions: HashMap::new(),
            events_tx,
            events,
            overflow: Arc::new(AtomicBool::new(false)),
            logged_limit: Arc::new(AtomicBool::new(false)),
        })
    }

    fn add_watch(&self, path: &Path, source: WatchSource) -> notify::Result<RecommendedWatcher> {
        #[cfg(test)]
        if let Some(error) = self.config.watch_error.as_ref().and_then(|hook| hook(path)) {
            return Err(error);
        }
        let tx = self.events_tx.clone();
        let overflow = self.overflow.clone();
        let logged_limit = self.logged_limit.clone();
        let session_dir = path.to_path_buf();
        let recursive = matches!(source, WatchSource::Session(_, _));
        let callback = move |result: notify::Result<Event>| {
            match &result {
                Ok(event) => {
                    if matches!(event.kind, EventKind::Access(_)) && !event.need_rescan() {
                        return;
                    }
                    if recursive {
                        match relevant_session_event(event, &session_dir) {
                            Ok(true) => {}
                            Ok(false) => return,
                            Err(error) => {
                                tracing::warn!(%error, "File watch event has an invalid UTF-8 path; event omitted");
                                return;
                            }
                        }
                    }
                }
                Err(error) => log_watch_error(error, &source, &logged_limit),
            }
            match tx.try_send(WatchEvent {
                source: source.clone(),
                result,
            }) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    if !overflow.swap(true, Ordering::Relaxed) {
                        tracing::warn!("Dashboard watch event channel is full; refresh scheduled");
                    }
                }
            }
        };
        if recursive {
            watch_session(path, callback)
        } else {
            let mut watcher = notify::recommended_watcher(callback)?;
            watcher.watch(path, RecursiveMode::NonRecursive)?;
            Ok(watcher)
        }
    }

    fn next_watch_id(&mut self) -> u64 {
        self.next_watch_id += 1;
        self.next_watch_id
    }

    pub(crate) fn watch_live(&mut self) -> bool {
        self.live_watcher = None;
        self.live_watch_id = self.next_watch_id();
        let source = WatchSource::Live(self.live_watch_id);
        let result = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.live_dir)
            .map_err(notify::Error::io)
            .and_then(|()| self.add_watch(&self.live_dir, source.clone()));
        match result {
            Ok(watcher) => {
                self.live_watcher = Some(watcher);
                self.live_failure = None;
                true
            }
            Err(error) => {
                log_watch_error(&error, &source, &self.logged_limit);
                self.live_watcher = None;
                self.live_failure = Some(watch_limit_error(&error));
                false
            }
        }
    }

    pub(crate) fn discover(&mut self) {
        let entries = match fs::read_dir(&self.live_dir) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = ?self.live_dir, %error, "Failed to list live session index");
                self.live_watcher = None;
                self.live_failure = Some(false);
                if error.kind() == std::io::ErrorKind::NotFound {
                    self.sessions.clear();
                }
                return;
            }
        };
        let mut present = HashSet::new();
        for entry in entries {
            let result = (|| -> Result<()> {
                let entry = entry?;
                let name = entry.file_name();
                let session_id = name
                    .to_str()
                    .context("Live session link name is invalid UTF-8")?;
                validate_session_id(session_id)?;
                let link = entry.path();
                let metadata = fs::symlink_metadata(&link)?;
                if !metadata.is_symlink() {
                    return Ok(());
                }
                let link_mtime = match metadata.modified() {
                    Ok(mtime) => Some(mtime),
                    Err(error) => {
                        tracing::warn!(?link, %error, "Failed to read live link modification time");
                        None
                    }
                };
                let target = fs::read_link(&link)?;
                tcode_encoding::path_to_str(&target)?;
                let session_dir = if target.is_absolute() {
                    target
                } else {
                    self.live_dir.join(target)
                };
                present.insert(session_id.to_string());
                if self.sessions.get(session_id).is_some_and(|runtime| {
                    runtime.link_mtime == link_mtime && runtime.session_dir == session_dir
                }) {
                    return Ok(());
                }
                self.sessions.remove(session_id);
                if !(self.config.probe)(&session_dir.join("server.sock")) {
                    remove_live_link(&link, link_mtime);
                    return Ok(());
                }
                let watch_id = self.next_watch_id();
                let source = WatchSource::Session(session_id.to_string(), watch_id);
                let (watcher, watch_limit) = match self.add_watch(&session_dir, source.clone()) {
                    Ok(watcher) => (Some(watcher), false),
                    Err(error) => {
                        log_watch_error(&error, &source, &self.logged_limit);
                        (None, watch_limit_error(&error))
                    }
                };
                let mut runtime = SessionRuntime {
                    session_id: session_id.to_string(),
                    tree: TreeState::new(session_dir.clone(), session_id.to_string()),
                    session_dir,
                    meta: None,
                    created_at: 0,
                    root_status: String::new(),
                    tmux_target: None,
                    watcher,
                    watch_id,
                    watch_limit,
                    link_mtime,
                    probe_failures: 0,
                    dirty: None,
                };
                runtime.refresh(true);
                runtime.created_at = runtime
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.created_at)
                    .unwrap_or(0);
                if runtime.state() == SessionState::Dead {
                    remove_live_link(&link, link_mtime);
                } else {
                    self.sessions.insert(session_id.to_string(), runtime);
                }
                Ok(())
            })();
            if let Err(error) = result {
                tracing::warn!(%error, "Failed to discover live session link");
            }
        }
        self.sessions.retain(|id, _| present.contains(id));
    }

    fn drop_session(&mut self, session_id: &str) {
        if let Some(runtime) = self.sessions.remove(session_id) {
            remove_live_link(&self.live_dir.join(session_id), runtime.link_mtime);
        }
    }

    pub(crate) fn handle_event(&mut self, event: WatchEvent) {
        match event.source {
            WatchSource::Live(watch_id) if watch_id == self.live_watch_id => match event.result {
                Ok(event) if self.live_watcher.is_some() => {
                    if event.need_rescan() {
                        self.overflow.store(true, Ordering::Relaxed);
                    } else if event.paths.contains(&self.live_dir)
                        && matches!(
                            event.kind,
                            EventKind::Remove(_)
                                | EventKind::Modify(notify::event::ModifyKind::Name(_))
                        )
                    {
                        self.live_watcher = None;
                        self.live_failure = Some(false);
                        self.sessions.clear();
                        tracing::warn!(path = ?self.live_dir, "Live session index watch was invalidated");
                    } else {
                        self.discover();
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    self.live_watcher = None;
                    self.live_failure = Some(watch_limit_error(&error));
                }
            },
            WatchSource::Live(_) => {}
            WatchSource::Session(id, watch_id) => {
                if let Some(runtime) = self.sessions.get_mut(&id)
                    && runtime.watch_id == watch_id
                {
                    match event.result {
                        Ok(event) if runtime.watcher.is_some() => {
                            if event.need_rescan() {
                                self.overflow.store(true, Ordering::Relaxed);
                            } else {
                                runtime.dirty.get_or_insert_with(|| {
                                    Instant::now() + self.config.coalescing_delay
                                });
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            runtime.watcher = None;
                            runtime.watch_limit = watch_limit_error(&error);
                            runtime.dirty = None;
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn live_watch_source(&self) -> WatchSource {
        WatchSource::Live(self.live_watch_id)
    }

    #[cfg(test)]
    pub(crate) fn session_watch_source(&self, session_id: &str) -> Option<WatchSource> {
        self.sessions
            .get(session_id)
            .map(|runtime| WatchSource::Session(session_id.to_string(), runtime.watch_id))
    }

    #[cfg(test)]
    pub(crate) async fn receive_event(&mut self) -> bool {
        if let Some(event) = self.events.recv().await {
            self.handle_event(event);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_overflow(&self) {
        self.overflow.store(true, Ordering::Relaxed);
    }

    pub(crate) fn coalesce_deadline(&self) -> Option<Instant> {
        self.sessions
            .values()
            .filter_map(|runtime| runtime.dirty)
            .min()
    }

    pub(crate) fn update_dirty(&mut self) {
        let now = Instant::now();
        let mut dead = Vec::new();
        for runtime in self.sessions.values_mut() {
            if runtime.dirty.is_some_and(|deadline| deadline <= now) && runtime.watcher.is_some() {
                runtime.refresh(false);
                if runtime.state() == SessionState::Dead {
                    dead.push(runtime.session_id.clone());
                }
            }
        }
        for id in dead {
            self.drop_session(&id);
        }
    }

    pub(crate) fn probe_sessions(&mut self) {
        let mut dead = Vec::new();
        for runtime in self.sessions.values_mut() {
            if (self.config.probe)(&runtime.session_dir.join("server.sock")) {
                runtime.probe_failures = 0;
            } else {
                runtime.probe_failures = runtime.probe_failures.saturating_add(1);
                if runtime.probe_failures >= self.config.failure_threshold {
                    dead.push(runtime.session_id.clone());
                }
            }
        }
        for id in dead {
            self.drop_session(&id);
        }
        if self.overflow.swap(false, Ordering::Relaxed) {
            // Reattach watches because an invalidation event can also be lost.
            if self.live_watcher.is_some() && self.watch_live() {
                self.discover();
            }
            let watched: Vec<_> = self
                .sessions
                .values()
                .filter(|runtime| runtime.watcher.is_some())
                .map(|runtime| (runtime.session_id.clone(), runtime.session_dir.clone()))
                .collect();
            for (id, dir) in watched {
                self.restore_session_watch(&id, &dir);
            }
        }
    }

    fn restore_session_watch(&mut self, id: &str, dir: &Path) {
        let watch_id = self.next_watch_id();
        let Some(runtime) = self.sessions.get_mut(id) else {
            return;
        };
        runtime.watcher = None;
        runtime.watch_id = watch_id;
        runtime.dirty = None;
        let source = WatchSource::Session(id.to_string(), watch_id);
        match self.add_watch(dir, source.clone()) {
            Ok(watcher) => {
                if let Some(runtime) = self.sessions.get_mut(id) {
                    runtime.watcher = Some(watcher);
                    runtime.watch_id = watch_id;
                    runtime.watch_limit = false;
                    runtime.refresh(true);
                    if runtime.state() == SessionState::Dead {
                        self.drop_session(id);
                    }
                }
            }
            Err(error) => {
                log_watch_error(&error, &source, &self.logged_limit);
                if let Some(runtime) = self.sessions.get_mut(id) {
                    runtime.watcher = None;
                    runtime.watch_limit = watch_limit_error(&error);
                    runtime.dirty = None;
                }
            }
        }
    }

    pub(crate) fn retry_watches(&mut self) {
        if self.live_watcher.is_none() && self.watch_live() {
            self.discover();
        }
        let missing: Vec<_> = self
            .sessions
            .values()
            .filter(|runtime| runtime.watcher.is_none())
            .map(|runtime| (runtime.session_id.clone(), runtime.session_dir.clone()))
            .collect();
        for (id, dir) in missing {
            self.restore_session_watch(&id, &dir);
        }
    }

    pub(crate) fn update(&self) -> WorkerUpdate {
        let mut snapshots: Vec<_> = self
            .sessions
            .values()
            .map(SessionRuntime::snapshot)
            .collect();
        snapshots.sort_by(|a, b| {
            a.cwd
                .is_none()
                .cmp(&b.cwd.is_none())
                .then_with(|| a.cwd.cmp(&b.cwd))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        let missing: Vec<_> = self
            .sessions
            .values()
            .filter(|runtime| runtime.watcher.is_none())
            .collect();
        WorkerUpdate {
            snapshots,
            watch_warning: watch_warning(
                self.live_failure,
                missing.len(),
                missing.iter().any(|runtime| runtime.watch_limit),
            ),
        }
    }
}

pub(crate) async fn run_worker(
    live_dir: PathBuf,
    config: WorkerConfig,
    updates: mpsc::Sender<WorkerUpdate>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let mut worker = DashWorker::new(live_dir, config)?;
    worker.watch_live();
    worker.discover();
    let mut liveness = tokio::time::interval_at(
        Instant::now() + worker.config.liveness_interval,
        worker.config.liveness_interval,
    );
    liveness.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut retry = tokio::time::interval_at(
        Instant::now() + worker.config.watch_retry_interval,
        worker.config.watch_retry_interval,
    );
    retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut previous: Option<WorkerUpdate> = None;
    loop {
        if *stop.borrow() {
            break;
        }
        let update = worker.update();
        if previous.as_ref() != Some(&update) {
            if previous
                .as_ref()
                .and_then(|update| update.watch_warning.as_ref())
                != update.watch_warning.as_ref()
            {
                if let Some(warning) = &update.watch_warning {
                    tracing::warn!(sessions = worker.sessions.values().filter(|runtime| runtime.watcher.is_none()).count(), %warning, "Dashboard file watches are unavailable");
                } else {
                    tracing::info!("Dashboard file watches restored");
                }
            }
            previous = Some(update.clone());
            tokio::select! {
                result = updates.send(update) => { if result.is_err() { break; } }
                _ = stop.changed() => break,
            }
        }
        let deadline = worker.coalesce_deadline();
        tokio::select! {
            Some(event) = worker.events.recv() => worker.handle_event(event),
            _ = liveness.tick() => worker.probe_sessions(),
            _ = retry.tick() => worker.retry_watches(),
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => worker.update_dirty(),
            _ = stop.changed() => break,
            _ = updates.closed() => break,
        }
    }
    Ok(())
}

fn session_pane_command(command: &str, session_id: &str) -> bool {
    let needle = format!("--session={session_id}");
    command.match_indices(&needle).any(|(start, _)| {
        matches!(
            command[start + needle.len()..].chars().next(),
            None | Some(' ' | '\'' | '"')
        )
    })
}

fn resolve_tmux_pane(
    pane_id: &str,
    query: &mut impl FnMut(&[&str]) -> Result<String>,
) -> Result<TmuxPane> {
    let pane = parse_tmux_pane(&query(&[
        "display-message",
        "-p",
        "-t",
        pane_id,
        "#{pane_id} #{window_id} #{session_name}",
    ])?)?;
    ensure!(pane.pane_id == pane_id, "tmux returned a different pane ID");
    Ok(pane)
}

pub(crate) fn switch_tmux_with(
    session: &SessionSnapshot,
    tmux: Option<&str>,
    mut query: impl FnMut(&[&str]) -> Result<String>,
) -> Result<()> {
    let server = parse_tmux_environment(tmux.context("Not inside tmux")?)?;
    let mut pane = None;
    if let Some(target) = &session.tmux_target {
        ensure!(
            target.socket_path == server.socket_path,
            "Session is in another tmux server"
        );
        if target.server_pid == server.server_pid {
            match resolve_tmux_pane(&target.pane_id, &mut query) {
                Ok(current) => pane = Some(current),
                Err(error) => {
                    tracing::warn!(session_id = %session.session_id, %error, "Stored tmux pane is unavailable; scanning panes");
                }
            }
        }
    }
    let pane = match pane {
        Some(pane) => pane,
        None => {
            let panes = query(&["list-panes", "-a", "-F", "#{pane_id} #{pane_start_command}"])?;
            let pane_id = panes.lines().find_map(|line| {
                let (pane_id, command) = line.split_once(' ')?;
                (valid_tmux_id(pane_id, '%') && session_pane_command(command, &session.session_id))
                    .then_some(pane_id)
            });
            resolve_tmux_pane(pane_id.context("Session has no tmux window")?, &mut query)?
        }
    };
    query(&["switch-client", "-t", &pane.tmux_session_name])?;
    query(&["select-window", "-t", &pane.window_id])?;
    Ok(())
}

fn switch_tmux(session: &SessionSnapshot) -> Result<()> {
    let tmux = match std::env::var("TMUX") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error).context("TMUX is invalid UTF-8"),
    };
    switch_tmux_with(session, tmux.as_deref(), tmux_output)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct RowKey {
    pub session_id: String,
    pub conversation_id: Option<String>,
}

impl RowKey {
    fn session(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            conversation_id: None,
        }
    }

    fn agent(session_id: &str, conversation_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            conversation_id: Some(conversation_id.to_string()),
        }
    }
}

pub(crate) struct VisibleRow<'a> {
    pub key: RowKey,
    pub parent: Option<RowKey>,
    pub session: &'a SessionSnapshot,
    pub agent: Option<&'a SubagentSnapshot>,
    pub connector: String,
}

fn append_agents<'a>(
    rows: &mut Vec<VisibleRow<'a>>,
    session: &'a SessionSnapshot,
    agents: &'a [SubagentSnapshot],
    parent: &RowKey,
    prefix: &str,
    collapsed: &HashSet<RowKey>,
) {
    for (index, agent) in agents.iter().enumerate() {
        let last = index + 1 == agents.len();
        let key = RowKey::agent(&session.session_id, &agent.conversation_id);
        rows.push(VisibleRow {
            key: key.clone(),
            parent: Some(parent.clone()),
            session,
            agent: Some(agent),
            connector: format!("{prefix}{}", if last { "└─ " } else { "├─ " }),
        });
        if !collapsed.contains(&key) {
            append_agents(
                rows,
                session,
                &agent.children,
                &key,
                &format!("{prefix}{}", if last { "   " } else { "│  " }),
                collapsed,
            );
        }
    }
}

fn collect_keys(session: &SessionSnapshot, keys: &mut HashSet<RowKey>) {
    fn agents(session_id: &str, nodes: &[SubagentSnapshot], keys: &mut HashSet<RowKey>) {
        for node in nodes {
            keys.insert(RowKey::agent(session_id, &node.conversation_id));
            agents(session_id, &node.children, keys);
        }
    }
    keys.insert(RowKey::session(&session.session_id));
    agents(&session.session_id, &session.subagents, keys);
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct DashState {
    pub snapshots: Vec<SessionSnapshot>,
    pub watch_warning: Option<String>,
    pub collapsed: HashSet<RowKey>,
    pub selected: usize,
    pub offset: usize,
    /// Session ids that are in `Approval`, with the time of the transition.
    /// The flash phase comes from `flash_epoch`.
    pub approval_since: HashMap<String, Instant>,
    /// Session ids that changed from a busy state to `Ready`, with the time of
    /// the transition. The flash phase comes from `flash_epoch`.
    pub done_since: HashMap<String, Instant>,
    /// Start of the shared flash clock. All flashing rows read their phase from
    /// it, so they flash together. `apply_update` sets it once.
    pub flash_epoch: Option<Instant>,
    pub status_message: Option<(String, Instant)>,
}

impl DashState {
    pub fn visible_rows(&self) -> Vec<VisibleRow<'_>> {
        let mut rows = Vec::new();
        for session in &self.snapshots {
            let key = RowKey::session(&session.session_id);
            rows.push(VisibleRow {
                key: key.clone(),
                parent: None,
                session,
                agent: None,
                connector: String::new(),
            });
            if !self.collapsed.contains(&key) {
                append_agents(
                    &mut rows,
                    session,
                    &session.subagents,
                    &key,
                    "    ",
                    &self.collapsed,
                );
            }
        }
        rows
    }

    fn selection_path(&self) -> Vec<RowKey> {
        let rows = self.visible_rows();
        let mut path = Vec::new();
        let mut row = rows.get(self.selected);
        while let Some(current) = row {
            path.push(current.key.clone());
            row = current
                .parent
                .as_ref()
                .and_then(|parent| rows.iter().find(|row| &row.key == parent));
        }
        path
    }

    fn restore_selection(&mut self, path: &[RowKey]) {
        let rows = self.visible_rows();
        let selected = path
            .iter()
            .find_map(|key| rows.iter().position(|row| &row.key == key));
        let last = rows.len().saturating_sub(1);
        self.selected = selected.unwrap_or_else(|| self.selected.min(last));
        self.offset = self.offset.min(last);
    }

    pub fn apply_update(&mut self, update: WorkerUpdate, now: Instant) {
        let selection = self.selection_path();
        let previous: HashMap<_, _> = self
            .snapshots
            .iter()
            .map(|session| (session.session_id.as_str(), session.state))
            .collect();
        let mut live = HashSet::new();
        let mut keys = HashSet::new();
        for session in &update.snapshots {
            let id = &session.session_id;
            live.insert(id.clone());
            collect_keys(session, &mut keys);
            if session.state == SessionState::Approval {
                self.approval_since.entry(id.clone()).or_insert(now);
            } else {
                self.approval_since.remove(id);
            }
            if session.state == SessionState::Ready {
                if previous.get(id.as_str()).is_some_and(|state| {
                    matches!(
                        state,
                        SessionState::Running | SessionState::Approval | SessionState::RateLimited
                    )
                }) {
                    self.done_since.insert(id.clone(), now);
                }
            } else {
                self.done_since.remove(id);
            }
        }
        self.approval_since.retain(|id, _| live.contains(id));
        self.done_since.retain(|id, _| live.contains(id));
        self.collapsed.retain(|key| keys.contains(key));
        self.snapshots = update.snapshots;
        self.watch_warning = update.watch_warning;
        self.flash_epoch.get_or_insert(now);
        self.restore_selection(&selection);
    }

    fn message(&mut self, text: impl Into<String>, now: Instant) {
        self.status_message = Some((text.into(), now + Duration::from_secs(3)));
    }

    pub fn handle_terminal_event(
        &mut self,
        event: TerminalEvent,
        now: Instant,
        mut switch: impl FnMut(&SessionSnapshot) -> Result<()>,
    ) -> bool {
        let TerminalEvent::Key(key) = event else {
            return false;
        };
        if key.kind != KeyEventKind::Press {
            return false;
        }
        self.status_message = None;
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
            KeyCode::Char('j') | KeyCode::Down => {
                self.selected =
                    (self.selected + 1).min(self.visible_rows().len().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char(' ') => {
                let selection = self.selection_path();
                if let Some(row) = self.visible_rows().get(self.selected)
                    && row
                        .agent
                        .map_or(!row.session.subagents.is_empty(), |agent| {
                            !agent.children.is_empty()
                        })
                {
                    let key = row.key.clone();
                    if !self.collapsed.remove(&key) {
                        self.collapsed.insert(key);
                    }
                }
                self.restore_selection(&selection);
            }
            KeyCode::Char('o') => {
                let rows = self.visible_rows();
                if let Some(row) = rows.get(self.selected) {
                    if row.agent.is_some() {
                        self.message("Press o on a session row", now);
                    } else {
                        let session = row.session.clone();
                        self.done_since.remove(&session.session_id);
                        if let Err(error) = switch(&session) {
                            tracing::warn!(session_id = %session.session_id, %error, "Failed to switch tmux window");
                            self.message(format!("{error:#}"), now);
                        }
                    }
                }
            }
            _ => {}
        }
        false
    }

    pub fn next_wake_at(&self, frame_at: Instant) -> Instant {
        frame_at + self.next_wake_in(frame_at)
    }

    pub fn next_wake_in(&self, now: Instant) -> Duration {
        let mut wake = Duration::from_secs(60);
        if !self.approval_since.is_empty() || !self.done_since.is_empty() {
            let epoch = self.flash_epoch.unwrap_or(now);
            wake = wake.min(next_boundary_in(now, epoch, FLASH_PERIOD_MS));
        }
        if let Some((_, expires)) = &self.status_message {
            wake = wake.min(expires.saturating_duration_since(now));
        }
        wake
    }
}

pub(crate) const FLASH_PERIOD_MS: u64 = 500;

/// Background of a session row in the bright phase of the ready flash.
pub(crate) const READY_FLASH_BG: Color = Color::Rgb(0, 130, 0);

/// Background of a session row in the bright phase of the approval flash.
pub(crate) const APPROVAL_FLASH_BG: Color = Color::Rgb(130, 110, 0);

/// Background of a selected row in the dim phase of a flash.
pub(crate) const FLASH_SELECTED_BG: Color = Color::White;

/// Text color on `FLASH_SELECTED_BG`.
pub(crate) const FLASH_SELECTED_FG: Color = Color::Black;

/// Return `true` in the bright half of the shared flash cycle.
pub(crate) fn flash_on(now: Instant, epoch: Instant) -> bool {
    (now.saturating_duration_since(epoch).as_millis() / u128::from(FLASH_PERIOD_MS))
        .is_multiple_of(2)
}

pub(crate) fn next_boundary_in(now: Instant, since: Instant, period_ms: u64) -> Duration {
    let elapsed_ns = now.saturating_duration_since(since).as_nanos();
    let period_ns = u128::from(period_ms) * 1_000_000;
    let remaining_ns = period_ns - elapsed_ns % period_ns;
    Duration::new(
        (remaining_ns / 1_000_000_000) as u64,
        (remaining_ns % 1_000_000_000) as u32,
    )
}

fn single_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn display_width(line: &Line<'_>) -> usize {
    line.styled_graphemes(Style::default())
        .map(|grapheme| usize::from(grapheme.symbol.cell_width()))
        .sum()
}

fn description_line(text: &str, width: usize, style: Style) -> Line<'static> {
    let line = Line::from(Span::styled(single_line(text), style));
    if display_width(&line) <= width {
        return line;
    }
    let dots = width.min(3);
    let mut clipped = slice_line(&line, 0, width - dots);
    clipped.spans.push(Span::styled(".".repeat(dots), style));
    clipped
}

fn session_status(state: SessionState) -> (&'static str, Color) {
    match state {
        SessionState::Running => ("RUNNING", Color::Yellow),
        SessionState::Ready => ("READY", Color::Green),
        SessionState::Approval => ("APPROVAL", Color::LightYellow),
        SessionState::RateLimited => ("RATE LIMITED", Color::Magenta),
        SessionState::Dead => ("DEAD", Color::Red),
    }
}

fn agent_status(status: &NodeStatus) -> (&'static str, Color) {
    match status {
        NodeStatus::Generating | NodeStatus::Running => ("RUNNING", Color::Yellow),
        NodeStatus::Permission => ("PERMISSION", Color::LightYellow),
        NodeStatus::Idle => ("IDLE", Color::DarkGray),
        NodeStatus::Succeeded => ("DONE", Color::Green),
        NodeStatus::Failed => ("FAILED", Color::Red),
        NodeStatus::Cancelled => ("CANCELLED", Color::Red),
        NodeStatus::Denied => ("DENIED", Color::Red),
    }
}

const MAX_PATH_WIDTH: usize = 32;

/// Bracketed project path field of a fixed width, so that the session label
/// starts at the same column on every row.
///
/// A shortened field keeps the end of the path because that end holds the
/// folder name. A session without a path leaves the field blank.
fn project_path_field(cwd: Option<&str>, budget: usize) -> Line<'static> {
    let style = Style::default().fg(Color::LightBlue);
    let mut line = match cwd.map(single_line).filter(|text| !text.is_empty()) {
        None => Line::default(),
        Some(text) => {
            let full = Line::from(Span::styled(text.clone(), style));
            if display_width(&full) + 2 <= budget {
                Line::from(Span::styled(format!("[{text}]"), style))
            } else {
                let shown = budget.saturating_sub(5);
                let offset = display_width(&full).saturating_sub(shown);
                let mut line =
                    Line::from(vec![Span::styled("[", style), Span::styled("...", style)]);
                line.spans.extend(slice_line(&full, offset, shown).spans);
                line.spans.push(Span::styled("]", style));
                line
            }
        }
    };
    line.spans.push(Span::raw(
        " ".repeat(budget.saturating_sub(display_width(&line))),
    ));
    line
}

pub(crate) fn render_row(
    row: &VisibleRow<'_>,
    state: &DashState,
    width: usize,
    now: Instant,
    selected: bool,
) -> ListItem<'static> {
    let field_width = width.min(12);
    let left_width = width - field_width;
    let ready_flash = row.agent.is_none() && state.done_since.contains_key(&row.session.session_id);
    let approval_flash =
        row.agent.is_none() && state.approval_since.contains_key(&row.session.session_id);
    let (left, description, description_style, label, mut status_style) =
        if let Some(agent) = row.agent {
            let style = Style::default().fg(if agent.status.is_running() {
                Color::LightCyan
            } else {
                Color::DarkGray
            });
            let (label, color) = agent_status(&agent.status);
            (
                Line::from(vec![
                    Span::styled(row.connector.clone(), Style::default().fg(Color::DarkGray)),
                    Span::styled("[agent]", style),
                ]),
                if agent.description.is_empty() {
                    agent.conversation_id.as_str()
                } else {
                    agent.description.as_str()
                },
                style,
                label,
                Style::default().fg(color),
            )
        } else {
            let session = row.session;
            let marker = if session.subagents.is_empty() {
                "    "
            } else if state.collapsed.contains(&row.key) {
                "[+] "
            } else {
                "[-] "
            };
            let marker_span = Span::styled(marker, Style::default().fg(Color::DarkGray));
            let marker_width = marker.len();
            let mut spans = vec![Span::styled("[", Style::default().fg(Color::Cyan))];
            if let Some(name) = &session.name {
                spans.push(Span::styled(
                    single_line(name),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(
                    format!(" ({})", session.session_id),
                    Style::default().fg(Color::DarkGray),
                ));
            } else {
                spans.push(Span::styled(
                    session.session_id.clone(),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            spans.push(Span::styled("]", Style::default().fg(Color::Cyan)));
            let label_line = Line::from(spans);
            // The path column takes at most a third of the row. The label and
            // the description keep the rest.
            let path_budget = MAX_PATH_WIDTH.min(left_width / 3);
            // Six columns hold "[", "...", one path character and "]".
            let path_field =
                (path_budget >= 6).then(|| project_path_field(session.cwd.as_deref(), path_budget));
            let label_budget = match &path_field {
                Some(field) => left_width
                    .saturating_sub(marker_width)
                    .saturating_sub(display_width(field))
                    .saturating_sub(1),
                None => left_width.saturating_sub(marker_width),
            };
            let mut left = Line::from(vec![marker_span]);
            if let Some(field) = path_field {
                left.spans.extend(field.spans);
                left.spans.push(Span::raw(" "));
            }
            left.spans
                .extend(slice_line(&label_line, 0, label_budget).spans);
            let (label, color) = session_status(session.state);
            (
                left,
                session.description.as_str(),
                Style::default(),
                label,
                Style::default().fg(color),
            )
        };
    let mut line = slice_line(&left, 0, left_width);
    let remaining = left_width.saturating_sub(display_width(&line));
    let gap = if row.agent.is_some() { 1 } else { 2 };
    if !description.is_empty() && remaining > gap {
        line.spans.push(Span::raw(" ".repeat(gap)));
        line.spans
            .extend(description_line(description, remaining - gap, description_style).spans);
    }
    line.spans.push(Span::raw(
        " ".repeat(left_width.saturating_sub(display_width(&line))),
    ));
    let label_line = slice_line(&Line::from(label), 0, field_width);
    line.spans.push(Span::raw(
        " ".repeat(field_width.saturating_sub(display_width(&label_line))),
    ));
    let on = state.flash_epoch.is_some_and(|epoch| flash_on(now, epoch));
    if ready_flash {
        status_style = if on {
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
    }
    let flashing = ready_flash || approval_flash;
    let selected_flash = selected && flashing;
    let mut row_style = Style::default();
    if on && ready_flash {
        row_style = row_style.bg(READY_FLASH_BG);
    } else if on && approval_flash {
        row_style = row_style.bg(APPROVAL_FLASH_BG);
    } else if selected_flash {
        row_style = row_style.bg(FLASH_SELECTED_BG);
    }
    if selected {
        // A reversed cell swaps its colors, so a reversed row hides the flash
        // background. A flashing row keeps the cursor with a fill color instead.
        row_style = row_style.add_modifier(if flashing {
            Modifier::BOLD
        } else {
            Modifier::BOLD | Modifier::REVERSED
        });
    }
    for mut span in label_line.spans {
        span.style = status_style;
        line.spans.push(span);
    }
    if selected_flash && !on {
        // The white fill needs dark text.
        for span in &mut line.spans {
            span.style = span.style.fg(FLASH_SELECTED_FG);
        }
    }
    let item = ListItem::new(line);
    // The item style paints the whole row. A span that sets no background keeps
    // this color.
    item.style(row_style)
}

fn running_count(agents: &[SubagentSnapshot]) -> usize {
    agents
        .iter()
        .map(|agent| usize::from(agent.status.is_running()) + running_count(&agent.children))
        .sum()
}

pub(crate) fn render(frame: &mut Frame<'_>, state: &mut DashState, now: Instant) {
    if state
        .status_message
        .as_ref()
        .is_some_and(|(_, expires)| now >= *expires)
    {
        state.status_message = None;
    }
    let areas = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(u16::from(state.watch_warning.is_some())),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(frame.area());
    let agents: usize = state
        .snapshots
        .iter()
        .map(|session| running_count(&session.subagents))
        .sum();
    let pending: usize = state
        .snapshots
        .iter()
        .map(|session| session.pending_count)
        .sum();
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " tcode dash ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    " {} sessions   {agents} running subagents   ",
                    state.snapshots.len()
                ),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{pending} pending approvals"),
                Style::default().fg(if pending > 0 {
                    Color::LightYellow
                } else {
                    Color::DarkGray
                }),
            ),
        ])),
        areas[0],
    );
    if state.snapshots.is_empty() {
        frame.render_widget(Paragraph::new("No sessions"), areas[1]);
    } else {
        let rows = state.visible_rows();
        let items: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                render_row(
                    row,
                    state,
                    usize::from(areas[1].width),
                    now,
                    index == state.selected,
                )
            })
            .collect();
        let mut selection = ListState::default()
            .with_offset(state.offset)
            .with_selected(Some(state.selected));
        frame.render_stateful_widget(List::new(items), areas[1], &mut selection);
        state.offset = selection.offset();
    }
    if let Some(warning) = &state.watch_warning {
        frame.render_widget(
            Paragraph::new(single_line(warning)).style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            areas[2],
        );
    }
    frame.render_widget(
        Paragraph::new("j/k move   space expand/collapse   o switch window   q quit")
            .style(Style::default().fg(Color::DarkGray)),
        areas[3],
    );
    if let Some((message, _)) = &state.status_message {
        frame.render_widget(
            Paragraph::new(single_line(message))
                .style(Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
            areas[4],
        );
    }
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Err(error) = disable_raw_mode() {
            tracing::warn!(%error, "Failed to disable raw mode");
        }
        if let Err(error) = execute!(io::stdout(), LeaveAlternateScreen) {
            tracing::warn!(%error, "Failed to leave alternate screen");
        }
    }
}

fn terminal_input() -> Result<mpsc::Receiver<TerminalEvent>> {
    let (sender, receiver) = mpsc::channel(64);
    std::thread::Builder::new()
        .name("dash-input".to_string())
        .spawn(move || {
            loop {
                match event::read() {
                    Ok(event) => {
                        if sender.blocking_send(event).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Failed to read terminal event");
                        break;
                    }
                }
            }
        })
        .context("Failed to start terminal input thread")?;
    Ok(receiver)
}

async fn run_ui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mut updates: mpsc::Receiver<WorkerUpdate>,
    mut events: mpsc::Receiver<TerminalEvent>,
) -> Result<()> {
    let mut state = DashState::default();
    let frame_at = Instant::now();
    terminal.draw(|frame| render(frame, &mut state, frame_at))?;
    let mut next_wake = state.next_wake_at(frame_at);
    loop {
        let quit = tokio::select! {
            event = events.recv() => state.handle_terminal_event(event.context("Terminal input stopped")?, Instant::now(), switch_tmux),
            update = updates.recv() => {
                state.apply_update(update.context("Dashboard worker stopped")?, Instant::now());
                while let Ok(update) = updates.try_recv() { state.apply_update(update, Instant::now()); }
                false
            }
            _ = tokio::time::sleep_until(next_wake) => false,
        };
        let frame_at = Instant::now();
        terminal.draw(|frame| render(frame, &mut state, frame_at))?;
        if quit {
            break;
        }
        next_wake = state.next_wake_at(frame_at);
    }
    Ok(())
}

pub fn run_dash() -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "tcode dash requires terminal stdin and stdout"
    );
    let live_dir = tcode_runtime::session::live_dir()?;
    let runtime =
        tokio::runtime::Handle::try_current().context("tcode dash requires a Tokio runtime")?;
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    let events = terminal_input()?;
    tokio::task::block_in_place(|| {
        runtime.block_on(async {
            let (updates_tx, updates_rx) = mpsc::channel(1);
            let (stop_tx, stop_rx) = watch::channel(false);
            let worker = tokio::spawn(run_worker(
                live_dir,
                WorkerConfig::default(),
                updates_tx,
                stop_rx,
            ));
            let ui_result = run_ui(&mut terminal, updates_rx, events).await;
            if let Err(error) = stop_tx.send(true) {
                tracing::debug!(%error, "Dashboard worker already stopped");
            }
            worker.abort();
            match worker.await {
                Ok(result) => result?,
                Err(error) if error.is_cancelled() => {}
                Err(error) => return Err(error).context("Dashboard worker task failed"),
            }
            ui_result
        })
    })
}
