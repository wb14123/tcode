use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use llm_rs::conversation::{Message, MessageEndStatus};
use notify::event::{AccessKind, CreateKind, DataChange, Flag, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use ratatui::style::{Color, Modifier};
use ratatui::widgets::List;
use tcode_runtime::session::{SessionMeta, SessionMode, register_live_link_at};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::dash::{
    APPROVAL_FLASH_BG, DashState, DashWorker, FLASH_PERIOD_MS, FLASH_SELECTED_BG,
    FLASH_SELECTED_FG, READY_FLASH_BG, SessionSnapshot, SessionState, TmuxTarget, WatchEvent,
    WorkerConfig, WorkerUpdate, derive_state, flash_on, next_boundary_in, parse_tmux_environment,
    parse_tmux_pane, read_tmux_target, relevant_session_event, remove_live_link, render,
    render_row, run_worker, switch_tmux_with, update_tmux_target_name_with, watch_limit_error,
    watch_warning, write_tmux_target_with,
};
use crate::subagent_tree::{NodeStatus, SubagentSnapshot};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-tmp/dash");
        fs::create_dir_all(&root)?;
        let path = root.join(uuid::Uuid::new_v4().to_string());
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let guard = Self(path);
        fs::create_dir(guard.path())?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        &self.0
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

fn target() -> TmuxTarget {
    TmuxTarget {
        socket_path: "/test/tmux/default".to_string(),
        server_pid: 12345,
        pane_id: "%12".to_string(),
        window_id: "@7".to_string(),
        window_name: "Build server".to_string(),
        tmux_session_name: "work with spaces".to_string(),
        updated_at_ms: 1,
    }
}

fn write_fixture(path: &Path, target: &TmuxTarget) -> Result<()> {
    fs::write(path.join("tmux.json"), serde_json::to_vec(target)?)?;
    Ok(())
}

fn fake_tmux(args: &[&str]) -> Result<String> {
    assert_eq!(&args[..4], &["display-message", "-p", "-t", "%12"]);
    match args[4] {
        "#{pane_id} #{window_id} #{session_name}" => Ok("%12 @7 work with spaces\n".to_string()),
        "#{window_name}" => Ok("Build server\n".to_string()),
        format => bail!("Unexpected tmux format: {format}"),
    }
}

#[test]
fn tmux_environment_parses_server_identity() -> Result<()> {
    let server = parse_tmux_environment("/test/tmux/default,12345,2")?;
    assert_eq!(server.socket_path, "/test/tmux/default");
    assert_eq!(server.server_pid, 12345);
    for invalid in [
        "",
        "/socket",
        "/socket,123",
        ",123,0",
        "/socket,x,0",
        "/socket,0,0",
    ] {
        assert!(parse_tmux_environment(invalid).is_err(), "{invalid:?}");
    }
    Ok(())
}

#[test]
fn tmux_pane_parsing_keeps_session_name_spaces() -> Result<()> {
    let pane = parse_tmux_pane("%12 @7 work with spaces\n")?;
    assert_eq!(pane.pane_id, "%12");
    assert_eq!(pane.window_id, "@7");
    assert_eq!(pane.tmux_session_name, "work with spaces");
    for invalid in [
        "",
        "%12",
        "%12 @7",
        "%12 @7 ",
        "12 @7 work",
        "% @7 work",
        "%12 7 work",
        "%12 @ work",
        "%12 @7 work\nextra",
        "%12 @7 work\r\n",
    ] {
        assert!(parse_tmux_pane(invalid).is_err(), "{invalid:?}");
    }
    Ok(())
}

#[test]
fn tmux_target_write_replaces_the_file_atomically() -> Result<()> {
    let dir = TestDir::new()?;
    fs::write(dir.path().join("tmux.json"), "old target")?;
    let mut calls = 0;
    write_tmux_target_with(dir.path(), "%12", "/test/tmux/default,12345,2", |args| {
        calls += 1;
        fake_tmux(args)
    })?;

    let actual = read_tmux_target(dir.path())?.ok_or_else(|| anyhow::anyhow!("Missing target"))?;
    let mut expected = target();
    expected.updated_at_ms = actual.updated_at_ms;
    assert_eq!(actual, expected);
    assert!(actual.updated_at_ms > 1);
    assert_eq!(calls, 2);
    assert!(!dir.path().join("tmux.json.tmp").try_exists()?);
    Ok(())
}

#[test]
fn tmux_target_write_keeps_window_name_spaces() -> Result<()> {
    let dir = TestDir::new()?;
    write_tmux_target_with(dir.path(), "%12", "/test/tmux/default,12345,2", |args| {
        if args[4] == "#{window_name}" {
            Ok("  Build server  \n".to_string())
        } else {
            fake_tmux(args)
        }
    })?;
    let stored = read_tmux_target(dir.path())?.ok_or_else(|| anyhow::anyhow!("Missing target"))?;
    assert_eq!(stored.window_name, "  Build server  ");
    Ok(())
}

#[test]
fn tmux_target_read_accepts_missing_and_rejects_corrupt_files() -> Result<()> {
    let dir = TestDir::new()?;
    assert_eq!(read_tmux_target(dir.path())?, None);
    for invalid in [b"{partial".as_slice(), b"{}", &[0xff]] {
        fs::write(dir.path().join("tmux.json"), invalid)?;
        assert_eq!(read_tmux_target(dir.path())?, None);
    }
    let mut invalid = target();
    invalid.pane_id = "12".to_string();
    write_fixture(dir.path(), &invalid)?;
    assert_eq!(read_tmux_target(dir.path())?, None);
    invalid = target();
    invalid.server_pid = 0;
    write_fixture(dir.path(), &invalid)?;
    assert_eq!(read_tmux_target(dir.path())?, None);
    Ok(())
}

#[test]
fn tmux_target_rename_preserves_the_stored_display_pane() -> Result<()> {
    let dir = TestDir::new()?;
    let original = target();
    write_fixture(dir.path(), &original)?;

    update_tmux_target_name_with(dir.path(), "%99", "Renamed window", |_, _| {
        bail!("A valid stored target must keep its pane")
    })?;

    let actual = read_tmux_target(dir.path())?.ok_or_else(|| anyhow::anyhow!("Missing target"))?;
    let expected = TmuxTarget {
        window_name: "Renamed window".to_string(),
        updated_at_ms: actual.updated_at_ms,
        ..original
    };
    assert_eq!(actual, expected);
    assert!(actual.updated_at_ms > 1);
    assert!(!dir.path().join("tmux.json.tmp").try_exists()?);
    Ok(())
}

#[test]
fn tmux_target_rename_uses_fallback_pane_for_missing_or_invalid_file() -> Result<()> {
    let dir = TestDir::new()?;
    for invalid in [None, Some("corrupt"), Some("{}")] {
        if let Some(value) = invalid {
            fs::write(dir.path().join("tmux.json"), value)?;
        }
        let mut fallback_calls = 0;
        update_tmux_target_name_with(dir.path(), "%12", "Build server", |path, pane_id| {
            fallback_calls += 1;
            assert_eq!(pane_id, "%12");
            write_tmux_target_with(path, pane_id, "/test/tmux/default,12345,2", fake_tmux)
        })?;
        assert_eq!(fallback_calls, 1);
        assert!(read_tmux_target(dir.path())?.is_some());
    }
    Ok(())
}

#[test]
fn tmux_target_query_failure_preserves_the_previous_file() -> Result<()> {
    let dir = TestDir::new()?;
    let original = target();
    write_fixture(dir.path(), &original)?;
    assert!(
        write_tmux_target_with(dir.path(), "%12", "/test/tmux/default,12345,2", |_| {
            bail!("pane lookup failed")
        })
        .is_err()
    );
    assert_eq!(read_tmux_target(dir.path())?, Some(original));
    assert!(!dir.path().join("tmux.json.tmp").try_exists()?);
    Ok(())
}

#[test]
fn tmux_target_rejects_a_different_resolved_pane() -> Result<()> {
    let dir = TestDir::new()?;
    assert!(
        write_tmux_target_with(dir.path(), "%12", "/test/tmux/default,12345,2", |_| {
            Ok("%13 @7 work\n".to_string())
        })
        .is_err()
    );
    assert!(!dir.path().join("tmux.json").try_exists()?);
    Ok(())
}

#[test]
fn tmux_target_write_errors_are_returned_and_temporary_file_is_removed() -> Result<()> {
    let dir = TestDir::new()?;
    fs::create_dir(dir.path().join("tmux.json"))?;
    assert!(
        write_tmux_target_with(dir.path(), "%12", "/test/tmux/default,12345,2", fake_tmux).is_err()
    );
    assert!(!dir.path().join("tmux.json.tmp").try_exists()?);
    assert!(dir.path().join("tmux.json").is_dir());
    Ok(())
}

fn worker_config() -> WorkerConfig {
    WorkerConfig {
        liveness_interval: Duration::from_secs(60),
        coalescing_delay: Duration::from_millis(20),
        watch_retry_interval: Duration::from_secs(60),
        probe: Arc::new(|_| true),
        ..WorkerConfig::default()
    }
}

struct TestWorker {
    updates: mpsc::Receiver<WorkerUpdate>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<Result<()>>>,
}

impl TestWorker {
    async fn start(live_dir: &Path, config: WorkerConfig) -> Result<(Self, WorkerUpdate)> {
        let (tx, updates) = mpsc::channel(1);
        let (stop, stop_rx) = watch::channel(false);
        let task = tokio::spawn(run_worker(live_dir.to_path_buf(), config, tx, stop_rx));
        let mut worker = Self {
            updates,
            stop,
            task: Some(task),
        };
        let initial = worker.wait_for(|_| true, || Ok(())).await?;
        Ok((worker, initial))
    }

    async fn wait_for(
        &mut self,
        matches: impl Fn(&WorkerUpdate) -> bool,
        mut retry: impl FnMut() -> Result<()>,
    ) -> Result<WorkerUpdate> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut retries = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_millis(500),
                Duration::from_millis(500),
            );
            loop {
                tokio::select! {
                    update = self.updates.recv() => {
                        let update = update.context("Worker stopped before the expected snapshot")?;
                        if matches(&update) { return Ok(update); }
                    }
                    _ = retries.tick() => retry()?,
                }
            }
        })
        .await
        .context("Timed out waiting for worker snapshot")?
    }

    async fn assert_quiet(&mut self, duration: Duration) -> Result<()> {
        match tokio::time::timeout(duration, self.updates.recv()).await {
            Err(_) => Ok(()),
            Ok(update) => bail!("Unexpected worker update: {update:?}"),
        }
    }

    async fn finish(mut self) -> Result<()> {
        if let Err(error) = self.stop.send(true) {
            tracing::debug!(%error, "Test worker already stopped");
        }
        let task = self.task.as_mut().context("Missing worker task")?;
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .context("Worker did not stop")?
            .context("Worker task failed")??;
        self.task = None;
        Ok(())
    }
}

impl Drop for TestWorker {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn session(root: &Path, id: &str, status: &str, created_at: u64) -> Result<PathBuf> {
    let dir = root.join("sessions").join(id);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("status.txt"), status)?;
    fs::write(dir.join("display.jsonl"), "")?;
    write_meta(&dir, Some(id), "Initial description", created_at)?;
    Ok(dir)
}

fn write_meta(dir: &Path, name: Option<&str>, description: &str, created_at: u64) -> Result<()> {
    let meta = SessionMeta {
        description: Some(description.to_string()),
        created_at: Some(created_at),
        last_active_at: None,
        mode: SessionMode::Normal,
        cwd: None,
        name: name.map(str::to_string),
    };
    fs::write(dir.join("session-meta.json"), serde_json::to_vec(&meta)?)?;
    Ok(())
}

fn write_meta_with_cwd(
    dir: &Path,
    name: Option<&str>,
    description: &str,
    created_at: u64,
    cwd: &str,
) -> Result<()> {
    let meta = SessionMeta {
        description: Some(description.to_string()),
        created_at: Some(created_at),
        last_active_at: None,
        mode: SessionMode::Normal,
        cwd: Some(cwd.to_string()),
        name: name.map(str::to_string),
    };
    fs::write(dir.join("session-meta.json"), serde_json::to_vec(&meta)?)?;
    Ok(())
}

fn session_change(worker: &mut DashWorker, session_id: &str, path: &Path) -> Result<()> {
    worker.handle_event(WatchEvent {
        source: worker
            .session_watch_source(session_id)
            .context("Missing session watcher")?,
        result: Ok(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Any)))
                .add_path(path.to_path_buf()),
        ),
    });
    Ok(())
}

async fn refresh_changed_session(
    worker: &mut DashWorker,
    session_id: &str,
    path: &Path,
) -> Result<()> {
    session_change(worker, session_id, path)?;
    tokio::time::sleep_until(
        worker
            .coalesce_deadline()
            .context("Missing dirty deadline")?,
    )
    .await;
    worker.update_dirty();
    Ok(())
}

fn snapshot_order(update: &WorkerUpdate) -> Vec<(&str, u64)> {
    update
        .snapshots
        .iter()
        .map(|session| (session.session_id.as_str(), session.created_at))
        .collect()
}

fn append_events(dir: &Path, events: &[Message]) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("display.jsonl"))?;
    for event in events {
        serde_json::to_writer(&mut file, event)?;
        writeln!(file)?;
    }
    Ok(())
}

fn tool_start(id: &str) -> Message {
    Message::ToolMessageStart {
        tool_call_id: id.to_string(),
        created_at: 0,
        tool_name: "bash".to_string(),
        tool_args: "{}".to_string(),
    }
}

fn subagent_start(id: &str) -> Message {
    Message::SubAgentStart {
        tool_call_id: format!("spawn-{id}"),
        conversation_id: id.to_string(),
        description: format!("Task for {id}"),
    }
}

#[test]
fn session_state_uses_the_required_precedence() {
    assert_eq!(
        derive_state("Shutdown\n", 3, true, true),
        SessionState::Dead
    );
    assert_eq!(
        derive_state("Rate limited; retrying at tomorrow", 1, true, true),
        SessionState::Approval
    );
    assert_eq!(
        derive_state("Rate limited; retrying at tomorrow", 0, true, true),
        SessionState::RateLimited
    );
    for status in [
        "",
        "\n",
        "Thinking...",
        "Streaming...",
        "Generating media...",
    ] {
        assert_eq!(
            derive_state(status, 0, false, false),
            SessionState::Running,
            "{status:?}"
        );
    }
    assert_eq!(derive_state("Ready", 0, true, false), SessionState::Running);
    assert_eq!(derive_state("Ready", 0, false, true), SessionState::Running);
    assert_eq!(
        derive_state("Ready\n", 0, false, false),
        SessionState::Ready
    );
    assert_eq!(
        derive_state("Unknown", 0, false, false),
        SessionState::Ready
    );
}

#[test]
fn session_event_mapping_filters_access_and_unrelated_paths() -> Result<()> {
    let root = Path::new("/test/session");
    let modify = EventKind::Modify(ModifyKind::Data(DataChange::Any));
    for name in [
        "display.jsonl",
        "status.txt",
        "session-meta.json",
        "tmux.json",
        "subagent-one/display.jsonl",
        "subagent-one/subagent-two/status.txt",
    ] {
        let event = Event::new(modify).add_path(root.join(name));
        assert!(relevant_session_event(&event, root)?, "{name}");
        let access = Event::new(EventKind::Access(AccessKind::Any)).add_path(root.join(name));
        assert!(!relevant_session_event(&access, root)?);
    }
    for name in [
        "tool-call-a.jsonl",
        "tool-call-a-status.txt",
        "token_usage.txt",
        "stdout.log",
        "stderr.log",
        "media/display.jsonl",
        "subagent-one/media/status.txt",
        "tmux.json.tmp",
        "other.json",
    ] {
        let event = Event::new(modify).add_path(root.join(name));
        assert!(!relevant_session_event(&event, root)?, "{name}");
    }
    for kind in [
        EventKind::Create(CreateKind::Folder),
        EventKind::Remove(RemoveKind::Folder),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
    ] {
        assert!(relevant_session_event(
            &Event::new(kind).add_path(root.join("subagent-one")),
            root
        )?);
    }
    assert!(!relevant_session_event(
        &Event::new(modify).add_path(PathBuf::from("/other/status.txt")),
        root
    )?);
    Ok(())
}

#[test]
fn session_event_mapping_reports_invalid_utf8_paths() {
    use std::os::unix::ffi::OsStringExt;
    let root = Path::new("/test/session");
    let path = root.join(std::ffi::OsString::from_vec(
        b"subagent-\xff/display.jsonl".to_vec(),
    ));
    let event = Event::new(EventKind::Create(CreateKind::Any)).add_path(path);
    assert!(relevant_session_event(&event, root).is_err());
}

#[test]
fn watch_errors_map_to_persistent_warning_text() {
    let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
    let other = notify::Error::generic("watch unavailable");
    assert!(watch_limit_error(&limit));
    assert!(!watch_limit_error(&other));
    assert_eq!(watch_warning(None, 0, false), None);
    assert_eq!(
        watch_warning(Some(false), 0, false).as_deref(),
        Some("Watch unavailable. The dashboard may not discover all sessions.")
    );
    assert_eq!(
        watch_warning(None, 2, false).as_deref(),
        Some("Watch unavailable for 2 sessions. Their state may not update.")
    );
    assert_eq!(
        watch_warning(Some(false), 2, false).as_deref(),
        Some(
            "Watch unavailable. The dashboard may not discover all sessions or update some sessions."
        )
    );
    let hint = if cfg!(target_os = "linux") {
        "Raise fs.inotify.max_user_watches."
    } else {
        "Raise the OS file watch limit."
    };
    assert!(watch_warning(Some(true), 0, false).is_some_and(|warning| warning.ends_with(hint)));
    assert!(watch_warning(None, 1, true).is_some_and(|warning| warning.ends_with(hint)));
    assert!(watch_warning(Some(false), 1, true).is_some_and(|warning| warning.ends_with(hint)));
}

#[test]
fn live_link_removal_requires_the_recorded_mtime() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let link = live.join("00000001");
    let mtime = fs::symlink_metadata(&link)?.modified()?;
    remove_live_link(&link, None);
    assert!(link.try_exists()?);
    remove_live_link(&link, Some(mtime + Duration::from_secs(1)));
    assert!(link.try_exists()?);
    remove_live_link(&link, Some(mtime));
    assert!(!link.try_exists()?);
    remove_live_link(&link, Some(mtime));
    fs::write(&link, "regular file")?;
    remove_live_link(&link, Some(fs::symlink_metadata(&link)?.modified()?));
    assert!(link.try_exists()?);
    Ok(())
}

#[tokio::test]
async fn worker_discovers_sorted_snapshots_and_ignores_unindexed_sessions() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    for (id, created_at) in [("00000003", 20), ("00000002", 10), ("00000001", 10)] {
        let session = session(dir.path(), id, "Ready", created_at)?;
        register_live_link_at(&live, &session)?;
    }
    session(dir.path(), "00000004", "Ready", 0)?;
    write_fixture(&dir.path().join("sessions/00000001"), &target())?;
    let (worker, initial) = TestWorker::start(&live, worker_config()).await?;
    assert_eq!(initial.watch_warning, None);
    assert_eq!(
        initial
            .snapshots
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>(),
        ["00000001", "00000002", "00000003"]
    );
    let first = &initial.snapshots[0];
    assert_eq!(first.name.as_deref(), Some("00000001"));
    assert_eq!(first.description, "Initial description");
    assert_eq!(first.created_at, 10);
    assert_eq!(first.state, SessionState::Ready);
    assert_eq!(first.pending_count, 0);
    assert_eq!(first.tmux_target, Some(target()));
    assert!(first.subagents.is_empty());
    worker.finish().await
}

#[tokio::test]
async fn worker_sorts_sessions_by_project_then_created_at() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    for (id, cwd, created_at) in [
        ("00000001", Some("/proj/b"), 10),
        ("00000002", Some("/proj/a"), 20),
        ("00000003", Some("/proj/a"), 10),
        ("00000004", None, 1),
        ("00000005", None, 0),
    ] {
        let session = session(dir.path(), id, "Ready", created_at)?;
        if let Some(cwd) = cwd {
            write_meta_with_cwd(&session, Some(id), "Initial description", created_at, cwd)?;
        }
        register_live_link_at(&live, &session)?;
    }
    let mut worker = DashWorker::new(live.clone(), worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    let update = worker.update();
    assert_eq!(
        update
            .snapshots
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>(),
        ["00000003", "00000002", "00000001", "00000005", "00000004"]
    );
    assert_eq!(update.snapshots[0].cwd.as_deref(), Some("/proj/a"));
    assert_eq!(update.snapshots[3].cwd, None);
    Ok(())
}

#[tokio::test]
async fn worker_snapshot_copies_cwd_from_metadata() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let cwd = "/home/user/proj/tcode";
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    write_meta_with_cwd(&session, Some("Build server"), "Build it", 1, cwd)?;
    register_live_link_at(&live, &session)?;
    let mut worker = DashWorker::new(live, worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    let update = worker.update();
    assert_eq!(update.snapshots.len(), 1);
    assert_eq!(update.snapshots[0].cwd.as_deref(), Some(cwd));
    Ok(())
}

#[tokio::test]
async fn missing_metadata_keeps_admission_order_until_link_replacement() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    let second = session(dir.path(), "00000002", "Ready", 10)?;
    fs::remove_file(first.join("session-meta.json"))?;
    register_live_link_at(&live, &first)?;
    register_live_link_at(&live, &second)?;
    let mut worker = DashWorker::new(live.clone(), worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    assert_eq!(
        snapshot_order(&worker.update()),
        [("00000001", 0), ("00000002", 10)]
    );

    write_meta(&first, Some("Recovered name"), "Recovered description", 30)?;
    refresh_changed_session(&mut worker, "00000001", &first.join("session-meta.json")).await?;
    let updated = worker.update();
    assert_eq!(
        snapshot_order(&updated),
        [("00000001", 0), ("00000002", 10)]
    );
    assert_eq!(updated.snapshots[0].name.as_deref(), Some("Recovered name"));
    assert_eq!(updated.snapshots[0].description, "Recovered description");

    let link = live.join("00000001");
    let replacement = live.join("replacement");
    symlink(&first, &replacement)?;
    set_link_mtime(
        &replacement,
        fs::symlink_metadata(&link)?.modified()? + Duration::from_secs(1),
    )?;
    fs::rename(replacement, link)?;
    worker.discover();
    let replaced = worker.update();
    assert_eq!(
        snapshot_order(&replaced),
        [("00000002", 10), ("00000001", 30)]
    );
    assert_eq!(
        replaced.snapshots[1].name.as_deref(),
        Some("Recovered name")
    );
    Ok(())
}

#[tokio::test]
async fn corrupt_and_recovered_metadata_keep_order_through_watch_recovery() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 10)?;
    let second = session(dir.path(), "00000002", "Ready", 20)?;
    register_live_link_at(&live, &first)?;
    register_live_link_at(&live, &second)?;
    let mut worker = DashWorker::new(live, worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    let expected = [("00000001", 10), ("00000002", 20)];
    assert_eq!(snapshot_order(&worker.update()), expected);

    fs::write(second.join("session-meta.json"), "{corrupt")?;
    refresh_changed_session(&mut worker, "00000002", &second.join("session-meta.json")).await?;
    let corrupt = worker.update();
    assert_eq!(snapshot_order(&corrupt), expected);
    assert_eq!(corrupt.snapshots[1].name, None);
    assert_eq!(corrupt.snapshots[1].description, "");

    write_meta(&second, Some("Recovered"), "New description", 1)?;
    worker.mark_overflow();
    worker.probe_sessions();
    let recovered = worker.update();
    assert_eq!(snapshot_order(&recovered), expected);
    assert_eq!(recovered.snapshots[1].name.as_deref(), Some("Recovered"));
    assert_eq!(recovered.snapshots[1].description, "New description");
    Ok(())
}

#[tokio::test]
async fn worker_creates_a_private_live_index() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let (worker, initial) = TestWorker::start(&live, worker_config()).await?;
    assert!(initial.snapshots.is_empty());
    assert_eq!(fs::metadata(&live)?.permissions().mode() & 0o777, 0o700);
    assert!(!dir.path().join("sessions").try_exists()?);
    worker.finish().await
}

#[tokio::test]
async fn live_index_events_add_and_remove_sessions() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    let (mut worker, initial) = TestWorker::start(&live, worker_config()).await?;
    assert!(initial.snapshots.is_empty());
    register_live_link_at(&live, &session)?;
    worker
        .wait_for(
            |update| update.snapshots.len() == 1,
            || register_live_link_at(&live, &session),
        )
        .await?;
    fs::remove_file(live.join("00000001"))?;
    worker
        .wait_for(
            |update| update.snapshots.is_empty(),
            || match fs::remove_file(live.join("00000001")) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            },
        )
        .await?;
    worker.finish().await
}

#[tokio::test]
async fn session_events_update_status_metadata_and_tmux_without_a_timer_tick() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let (mut worker, _) = TestWorker::start(&live, worker_config()).await?;
    fs::write(session.join("status.txt"), "Thinking...")?;
    worker
        .wait_for(
            |update| update.snapshots[0].state == SessionState::Running,
            || {
                fs::write(session.join("status.txt"), "Thinking...")?;
                Ok(())
            },
        )
        .await?;
    write_meta(&session, Some("New name"), "New description", 1)?;
    write_fixture(&session, &target())?;
    let update = worker
        .wait_for(
            |update| {
                update.snapshots[0].name.as_deref() == Some("New name")
                    && update.snapshots[0].tmux_target.is_some()
            },
            || {
                write_meta(&session, Some("New name"), "New description", 1)?;
                write_fixture(&session, &target())
            },
        )
        .await?;
    assert_eq!(update.snapshots[0].description, "New description");
    assert_eq!(update.snapshots[0].created_at, 1);
    worker.finish().await
}

#[tokio::test]
async fn display_events_update_running_tree_and_root_permissions() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let (mut worker, _) = TestWorker::start(&live, worker_config()).await?;
    let starts = [
        subagent_start("agent"),
        tool_start("tool"),
        Message::ToolRequestPermission {
            tool_call_id: "tool".to_string(),
        },
    ];
    append_events(&session, &starts)?;
    let update = worker
        .wait_for(
            |update| update.snapshots[0].state == SessionState::Approval,
            || append_events(&session, &starts),
        )
        .await?;
    let snapshot = &update.snapshots[0];
    assert_eq!(snapshot.pending_count, 1);
    assert_eq!(snapshot.subagents.len(), 1);
    assert_eq!(snapshot.subagents[0].conversation_id, "agent");
    assert_eq!(snapshot.subagents[0].description, "Task for agent");
    assert!(snapshot.subagents[0].status.is_running());
    let approved = [Message::ToolPermissionApproved {
        tool_call_id: "tool".to_string(),
    }];
    append_events(&session, &approved)?;
    let update = worker
        .wait_for(
            |update| update.snapshots[0].pending_count == 0,
            || append_events(&session, &approved),
        )
        .await?;
    assert_eq!(update.snapshots[0].state, SessionState::Running);
    let ended = [
        Message::ToolMessageEnd {
            tool_call_id: "tool".to_string(),
            end_status: MessageEndStatus::Succeeded,
            input_tokens: 0,
            output_tokens: 0,
        },
        Message::SubAgentEnd {
            conversation_id: "agent".to_string(),
            end_status: MessageEndStatus::Succeeded,
            response: Arc::new(String::new()),
            input_tokens: 0,
            output_tokens: 0,
        },
    ];
    append_events(&session, &ended)?;
    let update = worker
        .wait_for(
            |update| update.snapshots[0].state == SessionState::Ready,
            || append_events(&session, &ended),
        )
        .await?;
    assert!(update.snapshots[0].subagents.is_empty());
    worker.finish().await
}

#[tokio::test]
async fn snapshots_use_the_shared_tree_pending_count_and_nested_running_subtree() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    let child = session.join("subagent-parent");
    fs::create_dir(&child)?;
    append_events(
        &session,
        &[
            tool_start("root"),
            Message::ToolRequestPermission {
                tool_call_id: "root".to_string(),
            },
            subagent_start("parent"),
            Message::SubAgentWaitingPermission {
                conversation_id: "parent".to_string(),
            },
        ],
    )?;
    append_events(
        &child,
        &[
            tool_start("nested"),
            Message::ToolRequestPermission {
                tool_call_id: "nested".to_string(),
            },
            subagent_start("child"),
        ],
    )?;
    register_live_link_at(&live, &session)?;
    let (worker, initial) = TestWorker::start(&live, worker_config()).await?;
    assert_eq!(initial.snapshots[0].pending_count, 2);
    assert_eq!(initial.snapshots[0].state, SessionState::Approval);
    assert_eq!(
        initial.snapshots[0].subagents[0].status,
        NodeStatus::Permission
    );
    assert_eq!(
        initial.snapshots[0].subagents[0].children[0].conversation_id,
        "child"
    );
    worker.finish().await
}

#[tokio::test]
async fn link_replacement_rebuilds_the_runtime_even_for_the_same_target() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    append_events(&session, &[subagent_start("old")])?;
    register_live_link_at(&live, &session)?;
    let link = live.join("00000001");
    let old_mtime = fs::symlink_metadata(&link)?.modified()?;
    let (mut worker, initial) = TestWorker::start(&live, worker_config()).await?;
    assert_eq!(initial.snapshots[0].subagents[0].conversation_id, "old");
    let new_link = live.join("replacement");
    symlink(&session, &new_link)?;
    let new_mtime = old_mtime + Duration::from_secs(5);
    set_link_mtime(&new_link, new_mtime)?;
    // Equal-sized logs distinguish a rebuilt tree from an old file offset.
    let bytes = serde_json::to_string(&subagent_start("new"))? + "\n";
    fs::write(session.join("display.jsonl"), &bytes)?;
    fs::rename(&new_link, &link)?;
    worker
        .wait_for(
            |update| {
                update.snapshots[0]
                    .subagents
                    .first()
                    .is_some_and(|agent| agent.conversation_id == "new")
            },
            || {
                let temporary = live.join("replacement");
                symlink(&session, &temporary)?;
                set_link_mtime(&temporary, new_mtime)?;
                fs::rename(&temporary, &link)?;
                Ok(())
            },
        )
        .await?;
    worker.finish().await
}

fn set_link_mtime(path: &Path, mtime: SystemTime) -> Result<()> {
    use nix::sys::stat::UtimensatFlags;
    use nix::sys::stat::utimensat;
    use nix::sys::time::TimeSpec;
    let duration = mtime.duration_since(SystemTime::UNIX_EPOCH)?;
    let time = TimeSpec::from_duration(duration);
    utimensat(
        nix::fcntl::AT_FDCWD,
        path,
        &time,
        &time,
        UtimensatFlags::NoFollowSymlink,
    )?;
    Ok(())
}

#[tokio::test]
async fn first_failed_probe_removes_a_stale_link_without_adding_a_session() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let config = WorkerConfig {
        probe: Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            false
        }),
        ..worker_config()
    };
    let (worker, initial) = TestWorker::start(&live, config).await?;
    assert!(initial.snapshots.is_empty());
    assert!(!live.join("00000001").try_exists()?);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    worker.finish().await
}

#[tokio::test]
async fn two_failed_probes_drop_the_session_and_remove_the_stale_link() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let live_probe = Arc::new(AtomicBool::new(true));
    let probe = live_probe.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let config = WorkerConfig {
        liveness_interval: Duration::from_millis(80),
        probe: Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            probe.load(Ordering::Relaxed)
        }),
        ..worker_config()
    };
    let (mut worker, initial) = TestWorker::start(&live, config).await?;
    assert_eq!(initial.snapshots.len(), 1);
    live_probe.store(false, Ordering::Relaxed);
    wait_for_count(&calls, 2).await?;
    assert!(live.join("00000001").try_exists()?);
    let update = worker
        .wait_for(|update| update.snapshots.is_empty(), || Ok(()))
        .await?;
    assert!(update.snapshots.is_empty());
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert!(!live.join("00000001").try_exists()?);
    worker.finish().await
}

async fn wait_for_count(counter: &AtomicUsize, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while counter.load(Ordering::Relaxed) < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("Timed out waiting for socket probes")?;
    Ok(())
}

#[tokio::test]
async fn successful_probe_resets_the_failure_counter() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let config = WorkerConfig {
        liveness_interval: Duration::from_millis(30),
        probe: Arc::new(move |_| matches!(counter.fetch_add(1, Ordering::Relaxed), 0 | 2)),
        ..worker_config()
    };
    let (mut worker, _) = TestWorker::start(&live, config).await?;
    wait_for_count(&calls, 4).await?;
    assert!(live.join("00000001").try_exists()?);
    worker
        .wait_for(|update| update.snapshots.is_empty(), || Ok(()))
        .await?;
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    worker.finish().await
}

#[tokio::test]
async fn failed_watch_keeps_session_state_until_retry_then_clears_the_warning() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let fail = Arc::new(AtomicBool::new(true));
    let hook_fail = fail.clone();
    let watched_session = session.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let config = WorkerConfig {
        liveness_interval: Duration::from_millis(20),
        watch_retry_interval: Duration::from_millis(250),
        watch_error: Some(Arc::new(move |path| {
            if path == watched_session {
                counter.fetch_add(1, Ordering::Relaxed);
                if hook_fail.load(Ordering::Relaxed) {
                    return Some(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
                }
            }
            None
        })),
        ..worker_config()
    };
    let (mut worker, initial) = TestWorker::start(&live, config).await?;
    assert_eq!(initial.snapshots[0].state, SessionState::Ready);
    assert_eq!(initial.watch_warning, watch_warning(None, 1, true));
    fs::write(session.join("status.txt"), "Thinking...")?;
    write_meta(&session, Some("Updated while unwatched"), "Catch up", 1)?;
    worker.assert_quiet(Duration::from_millis(120)).await?;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    fail.store(false, Ordering::Relaxed);
    let update = worker
        .wait_for(|update| update.watch_warning.is_none(), || Ok(()))
        .await?;
    assert_eq!(update.snapshots[0].state, SessionState::Running);
    assert_eq!(
        update.snapshots[0].name.as_deref(),
        Some("Updated while unwatched")
    );
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    worker.assert_quiet(Duration::from_millis(300)).await?;
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    worker.finish().await
}

#[tokio::test]
async fn failed_live_watch_does_not_poll_and_retry_lists_the_index_once() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &first)?;
    let fail = Arc::new(AtomicBool::new(true));
    let hook_fail = fail.clone();
    let watched_live = live.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let config = WorkerConfig {
        liveness_interval: Duration::from_millis(20),
        watch_retry_interval: Duration::from_millis(250),
        watch_error: Some(Arc::new(move |path| {
            if path == watched_live {
                counter.fetch_add(1, Ordering::Relaxed);
                if hook_fail.load(Ordering::Relaxed) {
                    return Some(notify::Error::generic("injected watch failure"));
                }
            }
            None
        })),
        ..worker_config()
    };
    let (mut worker, initial) = TestWorker::start(&live, config).await?;
    assert_eq!(initial.snapshots.len(), 1);
    assert_eq!(initial.watch_warning, watch_warning(Some(false), 0, false));
    let second = session(dir.path(), "00000002", "Ready", 2)?;
    register_live_link_at(&live, &second)?;
    worker.assert_quiet(Duration::from_millis(120)).await?;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    fail.store(false, Ordering::Relaxed);
    let update = worker
        .wait_for(
            |update| update.watch_warning.is_none() && update.snapshots.len() == 2,
            || Ok(()),
        )
        .await?;
    assert_eq!(update.snapshots[1].session_id, "00000002");
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    worker.assert_quiet(Duration::from_millis(300)).await?;
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    worker.finish().await
}

#[tokio::test]
async fn changed_link_mtime_prevents_removal_during_a_failed_discovery_probe() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let link = live.join("00000001");
    let old_mtime = fs::symlink_metadata(&link)?.modified()?;
    let probe_link = link.clone();
    let config = WorkerConfig {
        probe: Arc::new(move |_| {
            if let Err(error) = set_link_mtime(&probe_link, old_mtime + Duration::from_secs(10)) {
                tracing::error!(%error, "Failed to change live link mtime during probe");
            }
            false
        }),
        watch_error: Some(Arc::new(|_| {
            Some(notify::Error::generic("Keep discovery deterministic"))
        })),
        ..worker_config()
    };
    let (worker, initial) = TestWorker::start(&live, config).await?;
    assert!(initial.snapshots.is_empty());
    assert!(link.try_exists()?);
    assert_eq!(
        fs::symlink_metadata(&link)?.modified()?,
        old_mtime + Duration::from_secs(10)
    );
    worker.finish().await
}

#[tokio::test]
async fn shutdown_drops_a_session_and_removes_its_link() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let (mut worker, _) = TestWorker::start(&live, worker_config()).await?;
    fs::write(session.join("status.txt"), "Shutdown")?;
    worker
        .wait_for(
            |update| update.snapshots.is_empty(),
            || {
                fs::write(session.join("status.txt"), "Shutdown")?;
                Ok(())
            },
        )
        .await?;
    assert!(!live.join("00000001").try_exists()?);
    worker.finish().await
}

#[tokio::test]
async fn corrupt_metadata_and_tmux_and_missing_status_use_safe_defaults() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    fs::write(session.join("session-meta.json"), [0xff])?;
    fs::write(session.join("tmux.json"), "{broken")?;
    fs::remove_file(session.join("status.txt"))?;
    register_live_link_at(&live, &session)?;
    let (worker, initial) = TestWorker::start(&live, worker_config()).await?;
    let snapshot = &initial.snapshots[0];
    assert_eq!(snapshot.state, SessionState::Running);
    assert_eq!(snapshot.name, None);
    assert_eq!(snapshot.description, "");
    assert_eq!(snapshot.created_at, 0);
    assert_eq!(snapshot.tmux_target, None);
    worker.finish().await
}

#[tokio::test]
async fn sustained_session_events_publish_within_each_first_event_deadline() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let config = WorkerConfig {
        coalescing_delay: Duration::from_millis(100),
        ..worker_config()
    };
    let (mut worker, _) = TestWorker::start(&live, config).await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut activity = tokio::time::interval(Duration::from_millis(20));
        let mut writes = 0;
        let mut last_seen = 0;
        let mut published = 0;
        loop {
            tokio::select! {
                _ = activity.tick() => {
                    writes += 1;
                    write_meta(&session, Some("Active"), &writes.to_string(), 1)?;
                }
                update = worker.updates.recv() => {
                    let update = update.context("Worker stopped during sustained activity")?;
                    let progress: usize = update.snapshots[0].description.parse()?;
                    assert!(progress > last_seen);
                    last_seen = progress;
                    published += 1;
                    if published == 3 {
                        assert!(writes >= 3);
                        return Ok::<(), anyhow::Error>(());
                    }
                }
            }
        }
    })
    .await
    .context("Sustained activity postponed session updates")??;
    worker.finish().await
}

#[tokio::test]
async fn unrelated_events_do_not_publish_updates() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let (mut worker, _) = TestWorker::start(&live, worker_config()).await?;
    for name in [
        "tool-call-a.jsonl",
        "tool-call-a-status.txt",
        "token_usage.txt",
        "stdout.log",
        "stderr.log",
    ] {
        fs::write(session.join(name), "ignored")?;
    }
    fs::create_dir(session.join("media"))?;
    fs::write(session.join("media/status.txt"), "Thinking...")?;
    worker.assert_quiet(Duration::from_millis(150)).await?;
    worker.finish().await
}

#[tokio::test]
async fn worker_stop_interrupts_a_full_update_channel() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let (worker, _) = TestWorker::start(&live, worker_config()).await?;
    fs::write(session.join("status.txt"), "Thinking...")?;
    tokio::time::sleep(Duration::from_millis(80)).await;
    fs::write(
        session.join("status.txt"),
        "Rate limited; retrying at tomorrow",
    )?;
    tokio::time::sleep(Duration::from_millis(80)).await;
    worker.finish().await
}

#[tokio::test]
async fn sessions_keep_independent_first_dirty_deadlines_until_refresh() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    let second = session(dir.path(), "00000002", "Ready", 2)?;
    register_live_link_at(&live, &first)?;
    register_live_link_at(&live, &second)?;
    let config = WorkerConfig {
        coalescing_delay: Duration::from_millis(100),
        ..worker_config()
    };
    let mut worker = DashWorker::new(live, config)?;
    worker.discover();
    fs::write(first.join("status.txt"), "Thinking...")?;
    let before = tokio::time::Instant::now();
    session_change(&mut worker, "00000001", &first.join("status.txt"))?;
    let first_deadline = worker
        .coalesce_deadline()
        .context("Missing first deadline")?;
    assert!(first_deadline >= before + Duration::from_millis(100));
    assert!(first_deadline <= tokio::time::Instant::now() + Duration::from_millis(100));
    tokio::time::sleep_until(first_deadline - Duration::from_millis(40)).await;
    fs::write(second.join("status.txt"), "Thinking...")?;
    session_change(&mut worker, "00000002", &second.join("status.txt"))?;
    for _ in 0..10 {
        session_change(&mut worker, "00000001", &first.join("status.txt"))?;
        session_change(&mut worker, "00000002", &second.join("status.txt"))?;
        assert_eq!(worker.coalesce_deadline(), Some(first_deadline));
    }
    tokio::time::sleep_until(first_deadline).await;
    worker.update_dirty();
    let first_update = worker.update();
    assert_eq!(first_update.snapshots[0].state, SessionState::Running);
    assert_eq!(first_update.snapshots[1].state, SessionState::Ready);
    let second_deadline = worker
        .coalesce_deadline()
        .context("Missing second deadline")?;
    assert!(second_deadline > first_deadline);
    session_change(&mut worker, "00000002", &second.join("status.txt"))?;
    assert_eq!(worker.coalesce_deadline(), Some(second_deadline));
    tokio::time::sleep_until(second_deadline).await;
    worker.update_dirty();
    assert_eq!(worker.update().snapshots[1].state, SessionState::Running);
    assert_eq!(worker.coalesce_deadline(), None);

    session_change(&mut worker, "00000001", &first.join("status.txt"))?;
    assert!(
        worker
            .coalesce_deadline()
            .is_some_and(|deadline| deadline > second_deadline)
    );
    Ok(())
}

#[test]
fn retired_watch_errors_do_not_invalidate_replacement_or_restored_watchers() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let mut worker = DashWorker::new(live.clone(), worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    let retired = worker
        .session_watch_source("00000001")
        .context("Missing initial watcher")?;
    let link = live.join("00000001");
    set_link_mtime(
        &link,
        fs::symlink_metadata(&link)?.modified()? + Duration::from_secs(1),
    )?;
    worker.discover();
    let replacement = worker
        .session_watch_source("00000001")
        .context("Missing replacement watcher")?;
    assert_ne!(retired, replacement);
    worker.handle_event(WatchEvent {
        source: retired,
        result: Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch)),
    });
    assert_eq!(worker.update().watch_warning, None);
    worker.handle_event(WatchEvent {
        source: replacement.clone(),
        result: Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch)),
    });
    assert_eq!(worker.update().watch_warning, watch_warning(None, 1, true));
    fs::write(session.join("status.txt"), "Thinking...")?;
    worker.probe_sessions();
    assert_eq!(worker.update().snapshots[0].state, SessionState::Ready);
    worker.retry_watches();
    assert_eq!(worker.update().snapshots[0].state, SessionState::Running);
    assert_eq!(worker.update().watch_warning, None);
    worker.handle_event(WatchEvent {
        source: replacement,
        result: Err(notify::Error::generic("retired watcher")),
    });
    assert_eq!(worker.update().watch_warning, None);
    Ok(())
}

#[test]
fn warning_stays_until_both_live_and_session_watches_are_restored() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let fail_live = Arc::new(AtomicBool::new(true));
    let fail_session = Arc::new(AtomicBool::new(true));
    let live_gate = fail_live.clone();
    let session_gate = fail_session.clone();
    let live_path = live.clone();
    let session_path = session.clone();
    let config = WorkerConfig {
        watch_error: Some(Arc::new(move |path| {
            if (path == live_path && live_gate.load(Ordering::Relaxed))
                || (path == session_path && session_gate.load(Ordering::Relaxed))
            {
                Some(notify::Error::new(notify::ErrorKind::MaxFilesWatch))
            } else {
                None
            }
        })),
        ..worker_config()
    };
    let mut worker = DashWorker::new(live, config)?;
    assert!(!worker.watch_live());
    worker.discover();
    assert_eq!(
        worker.update().watch_warning,
        watch_warning(Some(true), 1, true)
    );
    fail_live.store(false, Ordering::Relaxed);
    worker.retry_watches();
    assert_eq!(worker.update().watch_warning, watch_warning(None, 1, true));
    fail_session.store(false, Ordering::Relaxed);
    worker.retry_watches();
    assert_eq!(worker.update().watch_warning, None);
    Ok(())
}

#[test]
fn overflow_refreshes_watched_sessions_and_discovery_once() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &first)?;
    let mut worker = DashWorker::new(live.clone(), worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    let second = session(dir.path(), "00000002", "Ready", 2)?;
    register_live_link_at(&live, &second)?;
    fs::write(first.join("status.txt"), "Thinking...")?;
    append_events(&first, &[subagent_start("caught-up")])?;
    worker.mark_overflow();
    worker.probe_sessions();
    let update = worker.update();
    assert_eq!(update.snapshots.len(), 2);
    assert_eq!(update.snapshots[0].state, SessionState::Running);
    assert_eq!(
        update.snapshots[0].subagents[0].conversation_id,
        "caught-up"
    );
    fs::write(first.join("status.txt"), "Rate limited")?;
    worker.probe_sessions();
    assert_eq!(worker.update(), update);
    Ok(())
}

#[tokio::test]
async fn native_rescan_events_reattach_watches_and_full_refresh() -> Result<()> {
    for from_live_watch in [false, true] {
        let dir = TestDir::new()?;
        let live = dir.path().join("live");
        let first = session(dir.path(), "00000001", "Ready", 1)?;
        append_events(&first, &[subagent_start("old")])?;
        register_live_link_at(&live, &first)?;
        let mut worker = DashWorker::new(live.clone(), worker_config())?;
        assert!(worker.watch_live());
        worker.discover();
        let old_live_source = worker.live_watch_source();
        let old_session_source = worker
            .session_watch_source("00000001")
            .context("Missing initial session watcher")?;
        let old_length = fs::metadata(first.join("display.jsonl"))?.len();
        let replacement_log = serde_json::to_string(&subagent_start("new"))? + "\n";
        assert_eq!(replacement_log.len() as u64, old_length);
        fs::write(first.join("display.jsonl"), replacement_log)?;
        let child = first.join("subagent-new");
        fs::create_dir(&child)?;
        append_events(&child, &[subagent_start("nested")])?;
        let second = session(dir.path(), "00000002", "Ready", 2)?;
        register_live_link_at(&live, &second)?;

        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(relevant_session_event(&rescan, &first)?);
        worker.handle_event(WatchEvent {
            source: if from_live_watch {
                old_live_source.clone()
            } else {
                old_session_source.clone()
            },
            result: Ok(rescan),
        });
        worker.probe_sessions();
        let update = worker.update();
        assert_eq!(update.watch_warning, None);
        assert_eq!(update.snapshots.len(), 2);
        assert_ne!(worker.live_watch_source(), old_live_source);
        assert_ne!(
            worker.session_watch_source("00000001"),
            Some(old_session_source)
        );
        assert_eq!(update.snapshots[0].subagents.len(), 1);
        assert_eq!(update.snapshots[0].subagents[0].conversation_id, "new");
        assert_eq!(
            update.snapshots[0].subagents[0].children[0].conversation_id,
            "nested"
        );

        append_events(
            &child,
            &[
                tool_start("permission"),
                Message::ToolRequestPermission {
                    tool_call_id: "permission".to_string(),
                },
            ],
        )?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(deadline) = worker.coalesce_deadline() {
                    tokio::time::sleep_until(deadline).await;
                    worker.update_dirty();
                    if worker.update().snapshots[0].pending_count == 1 {
                        break;
                    }
                }
                assert!(worker.receive_event().await);
            }
        })
        .await
        .context("Rescan recovery did not restore the child directory watch")?;
    }
    Ok(())
}

#[test]
fn overflow_does_not_poll_failed_watches() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &first)?;
    let config = WorkerConfig {
        watch_error: Some(Arc::new(|_| {
            Some(notify::Error::new(notify::ErrorKind::MaxFilesWatch))
        })),
        ..worker_config()
    };
    let mut worker = DashWorker::new(live.clone(), config)?;
    assert!(!worker.watch_live());
    worker.discover();
    let initial = worker.update();
    let second = session(dir.path(), "00000002", "Ready", 2)?;
    register_live_link_at(&live, &second)?;
    fs::write(first.join("status.txt"), "Thinking...")?;
    worker.mark_overflow();
    worker.probe_sessions();
    assert_eq!(worker.update(), initial);
    Ok(())
}

#[tokio::test]
async fn live_directory_replacement_invalidates_and_restores_the_watch() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &first)?;
    let config = WorkerConfig {
        watch_retry_interval: Duration::from_millis(400),
        ..worker_config()
    };
    let (mut worker, initial) = TestWorker::start(&live, config).await?;
    assert_eq!(initial.snapshots.len(), 1);
    fs::rename(&live, dir.path().join("retired-live"))?;
    let failed = worker
        .wait_for(|update| update.watch_warning.is_some(), || Ok(()))
        .await?;
    assert!(failed.snapshots.is_empty());
    assert_eq!(failed.watch_warning, watch_warning(Some(false), 0, false));
    let second = session(dir.path(), "00000002", "Ready", 2)?;
    register_live_link_at(&live, &second)?;
    worker
        .wait_for(
            |update| {
                update.watch_warning.is_none()
                    && update.snapshots.len() == 1
                    && update.snapshots[0].session_id == "00000002"
            },
            || Ok(()),
        )
        .await?;
    let third = session(dir.path(), "00000003", "Ready", 3)?;
    register_live_link_at(&live, &third)?;
    worker
        .wait_for(
            |update| update.snapshots.len() == 2,
            || register_live_link_at(&live, &third),
        )
        .await?;
    worker.finish().await
}

#[tokio::test]
async fn drop_preserves_a_link_replaced_during_failed_probes() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let session = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &session)?;
    let link = live.join("00000001");
    let mtime = fs::symlink_metadata(&link)?.modified()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let watched_live = live.clone();
    let config = WorkerConfig {
        liveness_interval: Duration::from_millis(30),
        probe: Arc::new(move |_| counter.fetch_add(1, Ordering::Relaxed) == 0),
        watch_error: Some(Arc::new(move |path| {
            (path == watched_live)
                .then(|| notify::Error::generic("Keep link replacement undiscovered"))
        })),
        ..worker_config()
    };
    let (mut worker, _) = TestWorker::start(&live, config).await?;
    set_link_mtime(&link, mtime + Duration::from_secs(10))?;
    worker
        .wait_for(|update| update.snapshots.is_empty(), || Ok(()))
        .await?;
    assert!(link.try_exists()?);
    assert_eq!(
        fs::symlink_metadata(&link)?.modified()?,
        mtime + Duration::from_secs(10)
    );
    worker.finish().await
}

#[tokio::test]
async fn overflow_restores_the_live_watch_when_invalidation_was_lost() -> Result<()> {
    let dir = TestDir::new()?;
    let live = dir.path().join("live");
    let first = session(dir.path(), "00000001", "Ready", 1)?;
    register_live_link_at(&live, &first)?;
    let mut worker = DashWorker::new(live.clone(), worker_config())?;
    assert!(worker.watch_live());
    worker.discover();
    fs::rename(&live, dir.path().join("retired-live"))?;
    let second = session(dir.path(), "00000002", "Ready", 2)?;
    register_live_link_at(&live, &second)?;
    worker.mark_overflow();
    worker.probe_sessions();
    assert_eq!(worker.update().watch_warning, None);
    assert_eq!(worker.update().snapshots[0].session_id, "00000002");
    let third = session(dir.path(), "00000003", "Ready", 3)?;
    register_live_link_at(&live, &third)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while worker.update().snapshots.len() != 2 {
            assert!(worker.receive_event().await);
        }
    })
    .await
    .context("Overflow recovery did not restore live discovery")?;
    assert_eq!(worker.update().watch_warning, None);
    Ok(())
}

fn ui_session(id: &str, state: SessionState) -> SessionSnapshot {
    SessionSnapshot {
        session_id: id.to_string(),
        name: None,
        cwd: None,
        description: "Investigate the cache".to_string(),
        created_at: 0,
        state,
        pending_count: usize::from(state == SessionState::Approval),
        tmux_target: None,
        subagents: Vec::new(),
    }
}

fn with_cwd(mut session: SessionSnapshot, cwd: &str) -> SessionSnapshot {
    session.cwd = Some(cwd.to_string());
    session
}

fn ui_agent(id: &str, status: NodeStatus, children: Vec<SubagentSnapshot>) -> SubagentSnapshot {
    SubagentSnapshot {
        conversation_id: id.to_string(),
        description: format!("Task {id}"),
        status,
        children,
    }
}

fn ui_update(snapshots: Vec<SessionSnapshot>) -> WorkerUpdate {
    WorkerUpdate {
        snapshots,
        watch_warning: None,
    }
}

fn tree_session() -> SessionSnapshot {
    let mut session = ui_session("00000001", SessionState::Running);
    session.subagents = vec![
        ui_agent(
            "parent",
            NodeStatus::Succeeded,
            vec![ui_agent(
                "child",
                NodeStatus::Running,
                vec![ui_agent("leaf", NodeStatus::Permission, Vec::new())],
            )],
        ),
        ui_agent("sibling", NodeStatus::Generating, Vec::new()),
    ];
    session
}

fn press(state: &mut DashState, key: KeyCode, now: tokio::time::Instant) -> bool {
    state.handle_terminal_event(
        TerminalEvent::Key(KeyEvent::new(key, KeyModifiers::NONE)),
        now,
        |_| Ok(()),
    )
}

fn screen(
    state: &mut DashState,
    width: u16,
    height: u16,
    now: tokio::time::Instant,
) -> Result<Buffer> {
    let mut terminal = Terminal::new(TestBackend::new(width, height))?;
    terminal.draw(|frame| render(frame, state, now))?;
    Ok(terminal.backend().buffer().clone())
}

fn screen_text(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

fn row_screen(
    state: &DashState,
    row: usize,
    width: u16,
    now: tokio::time::Instant,
) -> Result<Buffer> {
    let rows = state.visible_rows();
    let item = render_row(&rows[row], state, usize::from(width), now, false);
    let mut terminal = Terminal::new(TestBackend::new(width, 1))?;
    terminal.draw(|frame| frame.render_widget(List::new(vec![item]), frame.area()))?;
    Ok(terminal.backend().buffer().clone())
}

#[test]
fn ui_visible_rows_collapse_sessions_and_each_agent_level() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![tree_session()]), now);
    let rows = state.visible_rows();
    assert_eq!(
        rows.iter()
            .map(|row| row.key.conversation_id.as_deref())
            .collect::<Vec<_>>(),
        vec![
            None,
            Some("parent"),
            Some("child"),
            Some("leaf"),
            Some("sibling")
        ]
    );
    assert_eq!(rows[1].connector, "    ├─ ");
    assert_eq!(rows[2].connector, "    │  └─ ");
    assert_eq!(rows[3].connector, "    │     └─ ");
    assert_eq!(rows[4].connector, "    └─ ");

    state.selected = 2;
    press(&mut state, KeyCode::Char(' '), now);
    assert_eq!(state.visible_rows().len(), 4);
    state.selected = 1;
    press(&mut state, KeyCode::Char(' '), now);
    assert_eq!(state.visible_rows().len(), 3);
    press(&mut state, KeyCode::Char(' '), now);
    assert_eq!(state.visible_rows().len(), 4);
    state.selected = 0;
    press(&mut state, KeyCode::Char(' '), now);
    assert_eq!(state.visible_rows().len(), 1);
    press(&mut state, KeyCode::Char(' '), now);
    assert_eq!(state.visible_rows().len(), 4);
    state.selected = 3;
    let collapsed = state.collapsed.clone();
    press(&mut state, KeyCode::Char(' '), now);
    assert_eq!(state.collapsed, collapsed);
}

#[test]
fn ui_keeps_snapshot_order_and_keys_are_scoped_by_session() {
    let now = tokio::time::Instant::now();
    let mut first = tree_session();
    first.session_id = "00000002".to_string();
    let mut second = tree_session();
    second.session_id = "00000001".to_string();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![first, second]), now);
    state.selected = 1;
    press(&mut state, KeyCode::Char(' '), now);
    let rows = state.visible_rows();
    assert_eq!(rows[0].session.session_id, "00000002");
    assert_eq!(rows[3].session.session_id, "00000001");
    assert_eq!(rows.len(), 8);
}

#[test]
fn ui_selection_clamps_and_clears_gone_collapse_keys() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![
            tree_session(),
            ui_session("00000002", SessionState::Ready),
        ]),
        now,
    );
    state.selected = 1;
    press(&mut state, KeyCode::Char(' '), now);
    state.selected = state.visible_rows().len() - 1;
    state.offset = state.selected;
    state.apply_update(
        ui_update(vec![ui_session("00000002", SessionState::Ready)]),
        now,
    );
    assert_eq!(state.selected, 0);
    assert_eq!(state.offset, 0);
    assert!(state.collapsed.is_empty());
    state.apply_update(ui_update(Vec::new()), now);
    assert_eq!(state.selected, 0);
    assert!(!press(&mut state, KeyCode::Char('j'), now));
    assert!(!press(&mut state, KeyCode::Char(' '), now));
    assert!(!press(&mut state, KeyCode::Char('o'), now));
}

#[test]
fn ui_selection_moves_to_nearest_parent_when_child_is_hidden() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![tree_session()]), now);
    state.selected = 3;
    let mut session = tree_session();
    session.subagents[0].children[0].children.clear();
    state.apply_update(ui_update(vec![session]), now);
    assert_eq!(state.selected, 2);
    assert_eq!(
        state.visible_rows()[state.selected]
            .key
            .conversation_id
            .as_deref(),
        Some("child")
    );
    let mut session = tree_session();
    session.subagents[0].children.clear();
    state.apply_update(ui_update(vec![session]), now);
    assert_eq!(state.selected, 1);
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Ready)]),
        now,
    );
    assert_eq!(state.selected, 0);
}

#[test]
fn ui_selection_follows_its_key_when_rows_are_inserted() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![ui_session("00000002", SessionState::Ready)]),
        now,
    );
    state.apply_update(
        ui_update(vec![
            tree_session(),
            ui_session("00000002", SessionState::Ready),
        ]),
        now,
    );
    assert_eq!(state.selected, 5);
}

#[test]
fn ui_keys_move_selection_and_only_press_events_change_state() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![tree_session()]), now);
    for key in [KeyCode::Char('j'), KeyCode::Down] {
        press(&mut state, key, now);
    }
    assert_eq!(state.selected, 2);
    for key in [KeyCode::Char('k'), KeyCode::Up] {
        press(&mut state, key, now);
    }
    assert_eq!(state.selected, 0);
    press(&mut state, KeyCode::Up, now);
    assert_eq!(state.selected, 0);
    for _ in 0..10 {
        press(&mut state, KeyCode::Down, now);
    }
    assert_eq!(state.selected, 4);
    state.status_message = Some(("Keep message".to_string(), now + Duration::from_secs(3)));
    let expected = format!("{state:?}");
    for event in [
        TerminalEvent::Resize(23, 7),
        TerminalEvent::FocusGained,
        TerminalEvent::FocusLost,
        TerminalEvent::Paste("q".to_string()),
        TerminalEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )),
        TerminalEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )),
    ] {
        assert!(!state.handle_terminal_event(event, now, |_| bail!("Unexpected switch")));
        assert_eq!(format!("{state:?}"), expected);
    }
    press(&mut state, KeyCode::Char('r'), now);
    assert!(state.status_message.is_none());
    assert_eq!(state.selected, 4);
    assert!(press(&mut state, KeyCode::Char('q'), now));
    assert!(state.handle_terminal_event(
        TerminalEvent::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        now,
        |_| Ok(())
    ));
}

#[test]
fn ui_done_flash_observes_busy_to_ready_and_survives_ready_updates() {
    let start = tokio::time::Instant::now();
    for busy in [
        SessionState::Running,
        SessionState::Approval,
        SessionState::RateLimited,
    ] {
        let mut state = DashState::default();
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            start,
        );
        assert!(state.done_since.is_empty());
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            start + Duration::from_secs(1),
        );
        assert!(state.done_since.is_empty());
        state.apply_update(
            ui_update(vec![ui_session("00000001", busy)]),
            start + Duration::from_secs(2),
        );
        assert!(state.done_since.is_empty());
        let done = start + Duration::from_secs(3);
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            done,
        );
        assert_eq!(state.done_since.get("00000001"), Some(&done));
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            done + Duration::from_secs(90),
        );
        assert_eq!(state.done_since.get("00000001"), Some(&done));
        state.apply_update(
            ui_update(vec![ui_session("00000001", busy)]),
            done + Duration::from_secs(91),
        );
        assert!(state.done_since.is_empty());
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            done + Duration::from_secs(92),
        );
        assert!(!state.done_since.is_empty());
        state.apply_update(ui_update(Vec::new()), done + Duration::from_secs(93));
        assert!(state.done_since.is_empty());
        assert!(state.approval_since.is_empty());
    }
}

#[test]
fn ui_first_busy_snapshot_and_dead_to_ready_do_not_start_done_flash() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Running)]),
        now,
    );
    assert!(state.done_since.is_empty());
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Dead)]),
        now,
    );
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Ready)]),
        now,
    );
    assert!(state.done_since.is_empty());
}

#[test]
fn ui_approval_flash_starts_immediately_keeps_epoch_and_clears() {
    let start = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Approval)]),
        start,
    );
    assert_eq!(state.approval_since.get("00000001"), Some(&start));
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Approval)]),
        start + Duration::from_secs(1),
    );
    assert_eq!(state.approval_since.get("00000001"), Some(&start));
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Running)]),
        start + Duration::from_secs(2),
    );
    assert!(state.approval_since.is_empty());
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Approval)]),
        start + Duration::from_secs(3),
    );
    assert_eq!(
        state.approval_since.get("00000001"),
        Some(&(start + Duration::from_secs(3)))
    );
    state.apply_update(ui_update(Vec::new()), start + Duration::from_secs(4));
    assert!(state.approval_since.is_empty());
}

#[test]
fn ui_switch_clears_done_before_action_including_errors() {
    let start = tokio::time::Instant::now();
    for fail in [false, true] {
        let mut state = DashState::default();
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Running)]),
            start,
        );
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            start,
        );
        let mut called = false;
        state.handle_terminal_event(
            TerminalEvent::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE)),
            start,
            |session| {
                called = true;
                assert_eq!(session.session_id, "00000001");
                if fail {
                    bail!("Not inside tmux");
                }
                Ok(())
            },
        );
        assert!(called);
        assert!(state.done_since.is_empty());
        if fail {
            assert_eq!(
                state.status_message,
                Some((
                    "Not inside tmux".to_string(),
                    start + Duration::from_secs(3)
                ))
            );
        } else {
            assert!(state.status_message.is_none());
        }
        state.apply_update(
            ui_update(vec![ui_session("00000001", SessionState::Ready)]),
            start + Duration::from_secs(1),
        );
        assert!(state.done_since.is_empty());
    }
}

#[test]
fn ui_switch_on_subagent_only_shows_a_message() {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![tree_session()]), now);
    state.selected = 1;
    state.done_since.insert("00000001".to_string(), now);
    assert!(!state.handle_terminal_event(
        TerminalEvent::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE)),
        now,
        |_| bail!("Must not switch from an agent")
    ));
    assert_eq!(
        state.status_message,
        Some((
            "Press o on a session row".to_string(),
            now + Duration::from_secs(3)
        ))
    );
    assert!(state.done_since.contains_key("00000001"));
}

#[test]
fn ui_flash_phases_toggle_at_elapsed_time_boundaries() {
    let start = tokio::time::Instant::now();
    let period = FLASH_PERIOD_MS;
    for (millis, on) in [
        (0, true),
        (period - 1, true),
        (period, false),
        (2 * period - 1, false),
        (2 * period, true),
        (3 * period - 1, true),
        (3 * period, false),
        (4 * period - 1, false),
        (4 * period, true),
        (20 * period + 123, true),
    ] {
        let now = start + Duration::from_millis(millis);
        assert_eq!(flash_on(now, start), on, "{millis}");
    }
    assert!(flash_on(start, start + Duration::from_secs(1)));
}

#[test]
fn ui_next_boundary_is_positive_and_returns_full_period_on_boundary() {
    let start = tokio::time::Instant::now();
    let period = FLASH_PERIOD_MS;
    for elapsed in [0, 1, period - 1, period, period + 1, 100_000 * period + 7] {
        let now = start + Duration::from_millis(elapsed);
        let wait = next_boundary_in(now, start, period);
        assert_eq!(wait, Duration::from_millis(period - elapsed % period));
        assert!(wait > Duration::ZERO && wait <= Duration::from_millis(period));
    }
}

#[test]
fn ui_next_boundary_keeps_submillisecond_precision() {
    let start = tokio::time::Instant::now();
    let period_ms = FLASH_PERIOD_MS;
    let period_ns = period_ms * 1_000_000;
    for elapsed_ns in [
        0,
        1,
        period_ns - 1,
        period_ns,
        period_ns + 1,
        100_000 * period_ns + 7,
    ] {
        assert_eq!(
            next_boundary_in(start + Duration::from_nanos(elapsed_ns), start, period_ms),
            Duration::from_nanos(period_ns - elapsed_ns % period_ns)
        );
    }
    assert_eq!(
        next_boundary_in(start, start + Duration::from_secs(1), period_ms),
        Duration::from_millis(period_ms)
    );
}

#[tokio::test]
async fn ui_frame_deadline_survives_a_draw_crossing_each_flash_boundary() -> Result<()> {
    for session_state in [SessionState::Approval, SessionState::Ready] {
        let start = tokio::time::Instant::now() - Duration::from_secs(10);
        let period = Duration::from_millis(FLASH_PERIOD_MS);
        let mut state = DashState::default();
        state.apply_update(
            ui_update(vec![ui_session("00000001", session_state)]),
            start,
        );
        if session_state == SessionState::Ready {
            state.done_since.insert("00000001".to_string(), start);
        }
        let frame_at = start + period - Duration::from_nanos(1);
        let first_frame = screen(&mut state, 90, 8, frame_at)?;
        let wake_at = state.next_wake_at(frame_at);
        assert_eq!(wake_at, start + period);
        let draw_finished_at = start + period + Duration::from_nanos(1);
        assert!(wake_at < draw_finished_at);
        tokio::time::timeout(Duration::from_millis(50), tokio::time::sleep_until(wake_at))
            .await
            .context("A crossed flash deadline did not wake immediately")?;
        let next_frame = screen(&mut state, 90, 8, draw_finished_at)?;
        if session_state == SessionState::Approval {
            assert_eq!(first_frame[(0, 1)].bg, APPROVAL_FLASH_BG);
            assert_eq!(next_frame[(0, 1)].bg, FLASH_SELECTED_BG);
        } else {
            assert_eq!(first_frame[(0, 1)].bg, READY_FLASH_BG);
            assert_eq!(next_frame[(0, 1)].bg, FLASH_SELECTED_BG);
            assert_eq!(first_frame[(85, 1)].fg, Color::LightGreen);
            assert_eq!(next_frame[(85, 1)].fg, FLASH_SELECTED_FG);
        }
        assert_eq!(state.next_wake_at(draw_finished_at), start + period * 2);
        assert_eq!(state.next_wake_at(start + period), start + period * 2);
    }
    Ok(())
}

#[tokio::test]
async fn ui_frame_deadline_survives_a_draw_crossing_status_expiry() -> Result<()> {
    let start = tokio::time::Instant::now() - Duration::from_secs(10);
    let expires = start + Duration::from_secs(3);
    let mut state = DashState {
        status_message: Some(("Switch failed".to_string(), expires)),
        ..DashState::default()
    };
    let frame_at = expires - Duration::from_nanos(1);
    let first_frame = screen(&mut state, 90, 8, frame_at)?;
    assert!(screen_text(&first_frame, 7).contains("Switch failed"));
    let wake_at = state.next_wake_at(frame_at);
    assert_eq!(wake_at, expires);
    let draw_finished_at = expires + Duration::from_nanos(1);
    assert!(wake_at < draw_finished_at);
    tokio::time::timeout(Duration::from_millis(50), tokio::time::sleep_until(wake_at))
        .await
        .context("A crossed status deadline did not wake immediately")?;
    let next_frame = screen(&mut state, 90, 8, draw_finished_at)?;
    assert!(!screen_text(&next_frame, 7).contains("Switch failed"));
    assert_eq!(state.status_message, None);
    assert_eq!(
        state.next_wake_at(draw_finished_at),
        draw_finished_at + Duration::from_secs(60)
    );
    Ok(())
}

#[test]
fn ui_next_wake_uses_approval_done_status_smallest_deadline_and_idle_cap() {
    let start = tokio::time::Instant::now();
    let mut state = DashState::default();
    assert_eq!(state.next_wake_in(start), Duration::from_secs(60));
    state.approval_since.insert("a".to_string(), start);
    // Without a clock start the countdown to the next boundary starts at `now`.
    assert_eq!(
        state.next_wake_in(start + Duration::from_millis(200)),
        Duration::from_millis(FLASH_PERIOD_MS)
    );
    state.flash_epoch = Some(start);
    assert_eq!(
        state.next_wake_in(start + Duration::from_millis(200)),
        Duration::from_millis(FLASH_PERIOD_MS - 200)
    );
    assert_eq!(
        state.next_wake_in(start + Duration::from_millis(FLASH_PERIOD_MS)),
        Duration::from_millis(FLASH_PERIOD_MS)
    );
    state.approval_since.clear();
    state.done_since.insert("a".to_string(), start);
    assert_eq!(
        state.next_wake_in(start + Duration::from_millis(200)),
        Duration::from_millis(FLASH_PERIOD_MS - 200)
    );
    state.done_since.clear();
    state.status_message = Some(("Error".to_string(), start + Duration::from_secs(3)));
    assert_eq!(state.next_wake_in(start), Duration::from_secs(3));
    state.approval_since.insert("a".to_string(), start);
    state
        .approval_since
        .insert("b".to_string(), start + Duration::from_millis(100));
    state
        .done_since
        .insert("c".to_string(), start + Duration::from_millis(700));
    let now = start + Duration::from_millis(2750);
    assert_eq!(state.next_wake_in(now), Duration::from_millis(250));
    state.status_message = Some(("Error".to_string(), now + Duration::from_millis(12)));
    assert_eq!(state.next_wake_in(now), Duration::from_millis(12));
    state.status_message = Some(("Error".to_string(), now));
    assert_eq!(state.next_wake_in(now), Duration::ZERO);
    assert_eq!(
        state.next_wake_in(now + Duration::from_secs(1)),
        Duration::ZERO
    );
}

#[test]
fn ui_render_has_title_counts_empty_state_warning_help_and_expiring_message() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    let empty = screen(&mut state, 150, 8, now)?;
    assert!(screen_text(&empty, 0).contains("tcode dash"));
    assert!(screen_text(&empty, 0).contains("0 sessions"));
    assert!(screen_text(&empty, 1).contains("No sessions"));
    assert!(screen_text(&empty, 6).contains("j/k move"));
    assert_eq!(empty[(1, 0)].fg, Color::Cyan);
    let mut session = tree_session();
    session.pending_count = 2;
    let warning = "Watch unavailable for 1 sessions. Their state may not update.";
    state.apply_update(
        WorkerUpdate {
            snapshots: vec![session],
            watch_warning: Some(warning.to_string()),
        },
        now,
    );
    state.status_message = Some(("Not inside tmux".to_string(), now + Duration::from_secs(3)));
    let buffer = screen(&mut state, 150, 8, now)?;
    assert!(
        screen_text(&buffer, 0).contains("1 sessions   3 running subagents   2 pending approvals")
    );
    assert_eq!(screen_text(&buffer, 5).trim_end(), warning);
    assert_eq!(buffer[(0, 5)].fg, Color::Yellow);
    assert!(buffer[(0, 5)].modifier.contains(Modifier::BOLD));
    assert!(screen_text(&buffer, 7).contains("Not inside tmux"));
    assert_eq!(buffer[(0, 7)].fg, Color::Red);
    screen(&mut state, 150, 8, now + Duration::from_secs(3))?;
    assert!(state.status_message.is_none());
    state.apply_update(ui_update(vec![tree_session()]), now);
    let cleared = screen(&mut state, 150, 8, now)?;
    for y in 0..8 {
        assert!(!screen_text(&cleared, y).contains("Watch unavailable"));
    }
    Ok(())
}

#[test]
fn ui_render_session_labels_markers_and_empty_agent_description() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut session = tree_session();
    session.name = Some("Build server".to_string());
    session.subagents[0].description.clear();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    let expanded = screen_text(&row_screen(&state, 0, 100, now)?, 0);
    assert!(expanded.starts_with("[-]"), "{expanded:?}");
    assert!(
        expanded.contains("[Build server (00000001)]  Investigate the cache"),
        "{expanded:?}"
    );
    assert!(screen_text(&row_screen(&state, 1, 100, now)?, 0).contains("[agent] parent"));
    press(&mut state, KeyCode::Char(' '), now);
    let collapsed = screen_text(&row_screen(&state, 0, 100, now)?, 0);
    assert!(collapsed.starts_with("[+]"), "{collapsed:?}");
    assert!(
        collapsed.contains("[Build server (00000001)]"),
        "{collapsed:?}"
    );
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Ready)]),
        now,
    );
    let plain = screen_text(&row_screen(&state, 0, 100, now)?, 0);
    assert!(
        plain.trim_start().starts_with("[00000001]  Investigate"),
        "{plain:?}"
    );
    Ok(())
}

#[test]
fn ui_render_shows_bracketed_project_path_before_label() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut session = with_cwd(
        ui_session("00000001", SessionState::Running),
        "/home/user/proj/tcode",
    );
    session.name = Some("Build server".to_string());
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    let buffer = row_screen(&state, 0, 100, now)?;
    let row = screen_text(&buffer, 0);
    assert!(row.starts_with("    [/home/user/proj/tcode]"), "{row:?}");
    let path_at = row
        .find("[/home/user/proj/tcode]")
        .context("Missing project path")?;
    let name_at = row.find("Build server").context("Missing session name")?;
    let id_at = row.find("(00000001)").context("Missing session id")?;
    assert!(path_at < name_at, "{row:?}");
    assert!(path_at < id_at, "{row:?}");
    assert_eq!(buffer[(4, 0)].fg, Color::LightBlue);
    Ok(())
}

#[test]
fn ui_render_truncates_project_path_from_start() -> Result<()> {
    let now = tokio::time::Instant::now();
    let long = "/home/user/projects/very-long-project-name/tcode/crates/dashboard";
    let mut session = with_cwd(ui_session("00000001", SessionState::Running), long);
    session.name = Some("Build server".to_string());
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    let row = screen_text(&row_screen(&state, 0, 60, now)?, 0);
    assert!(row.contains("[..."), "{row:?}");
    assert!(row.contains("dashboard]"), "{row:?}");
    assert!(!row.contains("/home/user"), "{row:?}");
    assert!(!row.contains("very-long-project-name"), "{row:?}");
    Ok(())
}

#[test]
fn ui_render_omits_project_path_when_cwd_missing() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut without_path = DashState::default();
    let mut session = ui_session("00000001", SessionState::Ready);
    session.name = Some("Build server".to_string());
    without_path.apply_update(ui_update(vec![session]), now);
    let row = screen_text(&row_screen(&without_path, 0, 100, now)?, 0);

    let mut with_path = DashState::default();
    let mut session = with_cwd(
        ui_session("00000002", SessionState::Ready),
        "/home/user/proj/tcode",
    );
    session.name = Some("Build server".to_string());
    with_path.apply_update(ui_update(vec![session]), now);
    let path_row = screen_text(&row_screen(&with_path, 0, 100, now)?, 0);

    let label_at = row.find("[Build server").context("Missing session label")?;
    assert_eq!(
        label_at,
        path_row
            .find("[Build server")
            .context("Missing session label on the path row")?
    );
    assert!(row[4..label_at].trim().is_empty(), "{row:?}");
    assert!(row.contains("Investigate the cache"), "{row:?}");
    assert!(!row.contains("..."), "{row:?}");
    Ok(())
}

#[test]
fn ui_render_agent_rows_have_no_project_path() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut session = with_cwd(
        ui_session("00000001", SessionState::Running),
        "/home/user/proj/tcode",
    );
    session.subagents = vec![ui_agent("parent", NodeStatus::Running, Vec::new())];
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    let session_row = screen_text(&row_screen(&state, 0, 100, now)?, 0);
    assert!(
        session_row.contains("[/home/user/proj/tcode]"),
        "{session_row:?}"
    );
    let agent_row = screen_text(&row_screen(&state, 1, 100, now)?, 0);
    assert!(agent_row.contains("[agent] Task parent"), "{agent_row:?}");
    assert!(!agent_row.contains("/home/user"), "{agent_row:?}");
    assert!(!agent_row.contains("proj"), "{agent_row:?}");
    Ok(())
}

#[test]
fn ui_rows_share_right_aligned_status_field_for_unicode_and_narrow_widths() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut session = tree_session();
    session.name = Some("编译 e\u{301} 👩‍💻".to_string());
    session.description = "界面 e\u{301} 👩‍💻 ".repeat(20);
    session.subagents[0].description = session.description.clone();
    session.subagents[0].status = NodeStatus::Running;
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    for width in 1..110 {
        let session = row_screen(&state, 0, width, now)?;
        let agent = row_screen(&state, 1, width, now)?;
        let field = width.min(12);
        for x in width - field..width {
            assert_eq!(
                session[(x, 0)].symbol(),
                agent[(x, 0)].symbol(),
                "width {width}, column {x}"
            );
        }
        if width >= 12 {
            let label: String = (width - 7..width)
                .map(|x| session[(x, 0)].symbol())
                .collect();
            assert_eq!(label, "RUNNING", "width {width}");
        }
        for x in 0..width {
            assert!(!session[(x, 0)].symbol().contains('\u{fffd}'));
        }
    }
    let session = row_screen(&state, 0, 70, now)?;
    assert!(screen_text(&session, 0).contains("..."));
    Ok(())
}

#[test]
fn ui_drops_description_before_label_and_folds_controls_to_spaces() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut session = ui_session("00000001", SessionState::Ready);
    session.name = Some("Name\nwith\tcontrols".to_string());
    session.description = "UNIQUE_DESCRIPTION".to_string();
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    let wide = screen_text(&row_screen(&state, 0, 100, now)?, 0);
    assert!(wide.contains("Name with controls"));
    assert!(wide.contains("UNIQUE_DESCRIPTION"));
    let narrow = screen_text(&row_screen(&state, 0, 25, now)?, 0);
    assert!(narrow.starts_with("    [Name wit"));
    assert!(!narrow.contains("UNIQUE"));
    assert!(narrow.ends_with("READY"));
    Ok(())
}

#[test]
fn ui_status_mapping_styles_every_agent_state_and_dims_ancestors() -> Result<()> {
    let now = tokio::time::Instant::now();
    for (status, label, color) in [
        (NodeStatus::Generating, "RUNNING", Color::Yellow),
        (NodeStatus::Running, "RUNNING", Color::Yellow),
        (NodeStatus::Permission, "PERMISSION", Color::LightYellow),
        (NodeStatus::Idle, "IDLE", Color::DarkGray),
        (NodeStatus::Succeeded, "DONE", Color::Green),
        (NodeStatus::Failed, "FAILED", Color::Red),
        (NodeStatus::Cancelled, "CANCELLED", Color::Red),
        (NodeStatus::Denied, "DENIED", Color::Red),
    ] {
        let running = status.is_running();
        let mut session = tree_session();
        session.subagents[0].status = status;
        let mut state = DashState::default();
        state.apply_update(ui_update(vec![session]), now);
        let buffer = row_screen(&state, 1, 90, now)?;
        assert!(screen_text(&buffer, 0).ends_with(label));
        assert_eq!(buffer[(89, 0)].fg, color);
        assert_eq!(
            buffer[(7, 0)].fg,
            if running {
                Color::LightCyan
            } else {
                Color::DarkGray
            }
        );
    }
    for (state_value, label, color) in [
        (SessionState::Running, "RUNNING", Color::Yellow),
        (SessionState::Ready, "READY", Color::Green),
        (SessionState::Approval, "APPROVAL", Color::LightYellow),
        (SessionState::RateLimited, "RATE LIMITED", Color::Magenta),
        (SessionState::Dead, "DEAD", Color::Red),
    ] {
        let mut state = DashState::default();
        state.apply_update(ui_update(vec![ui_session("00000001", state_value)]), now);
        let buffer = row_screen(&state, 0, 90, now)?;
        assert!(screen_text(&buffer, 0).ends_with(label));
        assert_eq!(buffer[(89, 0)].fg, color);
    }
    Ok(())
}

#[test]
fn ui_approval_background_covers_only_session_row_and_keeps_foreground() -> Result<()> {
    let now = tokio::time::Instant::now();
    let period = Duration::from_millis(FLASH_PERIOD_MS);
    let mut session = tree_session();
    session.state = SessionState::Approval;
    let mut state = DashState::default();
    state.apply_update(ui_update(vec![session]), now);
    let on = row_screen(&state, 0, 90, now)?;
    let off = row_screen(&state, 0, 90, now + period)?;
    let agent = row_screen(&state, 1, 90, now)?;
    for x in 0..90 {
        assert_eq!(on[(x, 0)].bg, APPROVAL_FLASH_BG);
        assert_eq!(on[(x, 0)].fg, off[(x, 0)].fg);
        assert_ne!(off[(x, 0)].bg, APPROVAL_FLASH_BG);
        assert_ne!(agent[(x, 0)].bg, APPROVAL_FLASH_BG);
    }
    let selected_on = screen(&mut state, 90, 10, now)?;
    let selected_off = screen(&mut state, 90, 10, now + period)?;
    for x in 0..90 {
        assert_eq!(selected_on[(x, 1)].bg, APPROVAL_FLASH_BG, "{x}");
        assert!(
            !selected_on[(x, 1)].modifier.contains(Modifier::REVERSED),
            "{x}"
        );
        assert_eq!(selected_off[(x, 1)].bg, FLASH_SELECTED_BG, "{x}");
        assert_eq!(selected_off[(x, 1)].fg, FLASH_SELECTED_FG, "{x}");
        assert!(
            !selected_off[(x, 1)].modifier.contains(Modifier::REVERSED),
            "{x}"
        );
    }
    Ok(())
}

#[test]
fn ui_ready_flash_paints_whole_row_with_green_background() -> Result<()> {
    let now = tokio::time::Instant::now();
    let period = Duration::from_millis(FLASH_PERIOD_MS);
    let busy = ui_session("00000002", SessionState::Running);
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![
            ui_session("00000001", SessionState::Running),
            busy.clone(),
        ]),
        now,
    );
    let mut done = ui_session("00000001", SessionState::Ready);
    done.subagents = vec![ui_agent("parent", NodeStatus::Succeeded, Vec::new())];
    state.apply_update(ui_update(vec![done, busy]), now);
    let on = row_screen(&state, 0, 90, now)?;
    let dim = row_screen(&state, 0, 90, now + period)?;
    for x in 0..90 {
        assert_eq!(on[(x, 0)].bg, READY_FLASH_BG, "{x}");
        assert_eq!(dim[(x, 0)].bg, Color::Reset, "{x}");
    }
    for x in 0..85 {
        assert_eq!(on[(x, 0)].fg, dim[(x, 0)].fg, "{x}");
    }
    for x in 85..90 {
        assert_eq!(on[(x, 0)].fg, Color::LightGreen, "{x}");
        assert!(on[(x, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(dim[(x, 0)].fg, Color::DarkGray, "{x}");
        assert!(!dim[(x, 0)].modifier.contains(Modifier::BOLD));
    }
    for row in [1, 2] {
        let on = row_screen(&state, row, 90, now)?;
        let dim = row_screen(&state, row, 90, now + period)?;
        for x in 0..90 {
            assert_eq!(on[(x, 0)].bg, Color::Reset, "row {row}, column {x}");
            assert_eq!(dim[(x, 0)].bg, Color::Reset, "row {row}, column {x}");
        }
    }
    Ok(())
}

#[test]
fn ui_flash_rows_share_one_clock() -> Result<()> {
    let t0 = tokio::time::Instant::now();
    let period = Duration::from_millis(FLASH_PERIOD_MS);
    let busy = ui_session("00000003", SessionState::Running);
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![
            ui_session("00000001", SessionState::Running),
            ui_session("00000002", SessionState::Running),
            busy.clone(),
        ]),
        t0,
    );
    state.apply_update(
        ui_update(vec![
            ui_session("00000001", SessionState::Ready),
            ui_session("00000002", SessionState::Running),
            busy.clone(),
        ]),
        t0,
    );
    state.apply_update(
        ui_update(vec![
            ui_session("00000001", SessionState::Ready),
            ui_session("00000002", SessionState::Ready),
            busy,
        ]),
        t0 + period / 2,
    );
    assert_eq!(state.flash_epoch, Some(t0));
    state.selected = 2;
    for cycle in 0..3u32 {
        let on = screen(&mut state, 90, 8, t0 + period * (2 * cycle))?;
        let dim = screen(&mut state, 90, 8, t0 + period * (2 * cycle + 1))?;
        for y in [1, 2] {
            assert_eq!(on[(0, y)].bg, READY_FLASH_BG, "cycle {cycle}, row {y}");
            assert_eq!(dim[(0, y)].bg, Color::Reset, "cycle {cycle}, row {y}");
        }
    }
    Ok(())
}

#[test]
fn ui_ready_flash_clears_when_state_leaves_ready() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Running)]),
        now,
    );
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Ready)]),
        now,
    );
    let flashing = row_screen(&state, 0, 90, now)?;
    assert_eq!(flashing[(0, 0)].bg, READY_FLASH_BG);
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Running)]),
        now + Duration::from_millis(FLASH_PERIOD_MS / 2),
    );
    // The shared clock is still in the bright phase at `now`.
    let running = row_screen(&state, 0, 90, now)?;
    for x in 0..90 {
        assert_eq!(running[(x, 0)].bg, Color::Reset, "{x}");
    }
    Ok(())
}

#[test]
fn ui_selected_flashing_row_keeps_the_flash_visible() -> Result<()> {
    let now = tokio::time::Instant::now();
    let period = Duration::from_millis(FLASH_PERIOD_MS);
    let mut state = DashState::default();
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Running)]),
        now,
    );
    let running = screen(&mut state, 90, 8, now)?;
    for x in 0..90 {
        assert!(running[(x, 1)].modifier.contains(Modifier::REVERSED), "{x}");
    }
    state.apply_update(
        ui_update(vec![ui_session("00000001", SessionState::Ready)]),
        now,
    );
    let on = screen(&mut state, 90, 8, now)?;
    let dim = screen(&mut state, 90, 8, now + period)?;
    assert_eq!(state.selected, 0);
    for x in 0..90 {
        assert_eq!(on[(x, 1)].bg, READY_FLASH_BG, "{x}");
        assert_eq!(dim[(x, 1)].bg, FLASH_SELECTED_BG, "{x}");
        assert_eq!(dim[(x, 1)].fg, FLASH_SELECTED_FG, "{x}");
        assert!(dim[(x, 1)].modifier.contains(Modifier::BOLD), "{x}");
        assert!(!on[(x, 1)].modifier.contains(Modifier::REVERSED), "{x}");
        assert!(!dim[(x, 1)].modifier.contains(Modifier::REVERSED), "{x}");
    }
    assert_eq!(on[(85, 1)].fg, Color::LightGreen);
    Ok(())
}

#[test]
fn ui_scrolls_selected_row_and_renders_tiny_or_resized_terminals() -> Result<()> {
    let now = tokio::time::Instant::now();
    let mut state = DashState::default();
    state.apply_update(
        ui_update(
            (0..20)
                .map(|id| ui_session(&format!("{id:08}"), SessionState::Ready))
                .collect(),
        ),
        now,
    );
    state.selected = 19;
    let buffer = screen(&mut state, 70, 7, now)?;
    assert!(state.offset > 0);
    assert!((1..5).any(|y| screen_text(&buffer, y).contains("00000019")));
    for width in [0, 1, 5, 11, 12, 13, 20, 70] {
        for height in 0..6 {
            screen(&mut state, width, height, now)?;
        }
    }
    Ok(())
}

struct TmuxStub {
    calls: VecDeque<(Vec<String>, Result<String>)>,
}

impl TmuxStub {
    fn new(calls: Vec<(&[&str], Result<&str>)>) -> Self {
        Self {
            calls: calls
                .into_iter()
                .map(|(args, reply)| {
                    (
                        args.iter().map(|arg| (*arg).to_string()).collect(),
                        reply.map(str::to_string),
                    )
                })
                .collect(),
        }
    }

    fn query(&mut self, args: &[&str]) -> Result<String> {
        let (expected, reply) = self.calls.pop_front().context("Unexpected tmux command")?;
        assert_eq!(args, expected, "tmux command arguments");
        reply
    }

    fn finish(self) {
        assert!(self.calls.is_empty(), "Some tmux commands were not run");
    }
}

#[test]
fn tmux_switch_resolves_moved_pane_and_uses_current_window_and_session() -> Result<()> {
    let mut session = ui_session("00000001", SessionState::Ready);
    session.tmux_target = Some(target());
    let mut stub = TmuxStub::new(vec![
        (
            &[
                "display-message",
                "-p",
                "-t",
                "%12",
                "#{pane_id} #{window_id} #{session_name}",
            ],
            Ok("%12 @99 moved session\n"),
        ),
        (&["switch-client", "-t", "moved session"], Ok("")),
        (&["select-window", "-t", "@99"], Ok("")),
    ]);
    switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |args| {
        stub.query(args)
    })?;
    stub.finish();
    Ok(())
}

#[test]
fn tmux_switch_rejects_outside_tmux_other_server_and_invalid_environment() {
    let mut session = ui_session("00000001", SessionState::Ready);
    session.tmux_target = Some(target());
    for (environment, expected) in [
        (None, "Not inside tmux"),
        (
            Some("/other/server,12345,0"),
            "Session is in another tmux server",
        ),
        (Some("/socket,invalid,0"), "TMUX has an invalid server PID"),
    ] {
        let error = switch_tmux_with(&session, environment, |_| bail!("Must not run tmux"))
            .expect_err("Expected tmux validation error");
        assert_eq!(error.to_string(), expected);
    }
}

#[test]
fn tmux_switch_falls_back_when_target_is_missing_server_restarts_or_pane_is_gone() -> Result<()> {
    for scenario in ["missing", "restart", "closed", "mismatch", "invalid reply"] {
        let mut session = ui_session("00000001", SessionState::Ready);
        if scenario != "missing" {
            let mut target = target();
            if scenario == "restart" {
                target.server_pid = 1;
            }
            session.tmux_target = Some(target);
        }
        let mut calls: Vec<(&[&str], Result<&str>)> = Vec::new();
        if matches!(scenario, "closed" | "mismatch" | "invalid reply") {
            calls.push((
                &[
                    "display-message",
                    "-p",
                    "-t",
                    "%12",
                    "#{pane_id} #{window_id} #{session_name}",
                ],
                match scenario {
                    "closed" => Err(anyhow::anyhow!("Pane closed")),
                    "mismatch" => Ok("%99 @1 wrong pane\n"),
                    _ => Ok("invalid reply"),
                },
            ));
        }
        calls.extend([
            (
                &["list-panes", "-a", "-F", "#{pane_id} #{pane_start_command}"][..],
                Ok("%20 tcode tree --session=00000001\n"),
            ),
            (
                &[
                    "display-message",
                    "-p",
                    "-t",
                    "%20",
                    "#{pane_id} #{window_id} #{session_name}",
                ][..],
                Ok("%20 @55 current session\n"),
            ),
            (&["switch-client", "-t", "current session"][..], Ok("")),
            (&["select-window", "-t", "@55"][..], Ok("")),
        ]);
        let mut stub = TmuxStub::new(calls);
        switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |args| {
            stub.query(args)
        })?;
        stub.finish();
    }
    Ok(())
}

#[test]
fn tmux_fallback_matches_exact_root_session_and_accepts_command_quoting() -> Result<()> {
    for suffix in ["", " --flag", "'", "\""] {
        let session = ui_session("00000001", SessionState::Ready);
        let list = format!(
            "malformed line\n%bad tcode --session=00000001\n%1 tcode --session=00000001/subagent-child\n%2 tcode --session=00000001x\n%3 tcode --session=00000001_\n%4 tcode --session=00000001-\n%5 sh -c 'tcode tree --session=00000001{suffix}\n"
        );
        let mut stub = TmuxStub::new(vec![
            (
                &["list-panes", "-a", "-F", "#{pane_id} #{pane_start_command}"],
                Ok(&list),
            ),
            (
                &[
                    "display-message",
                    "-p",
                    "-t",
                    "%5",
                    "#{pane_id} #{window_id} #{session_name}",
                ],
                Ok("%5 @2 work\n"),
            ),
            (&["switch-client", "-t", "work"], Ok("")),
            (&["select-window", "-t", "@2"], Ok("")),
        ]);
        switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |args| {
            stub.query(args)
        })?;
        stub.finish();
    }
    Ok(())
}

#[test]
fn tmux_fallback_reports_no_window_and_command_failures() {
    let session = ui_session("00000001", SessionState::Ready);
    let mut stub = TmuxStub::new(vec![(
        &["list-panes", "-a", "-F", "#{pane_id} #{pane_start_command}"],
        Ok("%1 tcode --session=00000001/subagent-a\n%2 tcode --session=000000010\n"),
    )]);
    let error = switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |args| {
        stub.query(args)
    })
    .expect_err("No root pane should match");
    assert_eq!(error.to_string(), "Session has no tmux window");
    stub.finish();
    let error = switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |_| {
        bail!("list-panes failed")
    })
    .expect_err("Scan should fail");
    assert_eq!(error.to_string(), "list-panes failed");
}

#[test]
fn tmux_switch_propagates_each_switch_command_error_and_stops() {
    for failed_command in ["switch-client", "select-window"] {
        let mut session = ui_session("00000001", SessionState::Ready);
        session.tmux_target = Some(target());
        let mut calls = vec![(
            &[
                "display-message",
                "-p",
                "-t",
                "%12",
                "#{pane_id} #{window_id} #{session_name}",
            ][..],
            Ok("%12 @7 work with spaces\n"),
        )];
        if failed_command == "switch-client" {
            calls.push((
                &["switch-client", "-t", "work with spaces"],
                Err(anyhow::anyhow!("Switch failed")),
            ));
        } else {
            calls.push((&["switch-client", "-t", "work with spaces"], Ok("")));
            calls.push((
                &["select-window", "-t", "@7"],
                Err(anyhow::anyhow!("Switch failed")),
            ));
        }
        let mut stub = TmuxStub::new(calls);
        let error = switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |args| {
            stub.query(args)
        })
        .expect_err("Switch should fail");
        assert_eq!(error.to_string(), "Switch failed");
        stub.finish();
    }
}

#[test]
fn tmux_invalid_target_file_uses_fallback_without_a_server() -> Result<()> {
    let dir = TestDir::new()?;
    fs::write(dir.path().join("tmux.json"), "{partial")?;
    let mut session = ui_session("00000001", SessionState::Ready);
    session.tmux_target = read_tmux_target(dir.path())?;
    assert!(session.tmux_target.is_none());
    let mut stub = TmuxStub::new(vec![
        (
            &["list-panes", "-a", "-F", "#{pane_id} #{pane_start_command}"],
            Ok("%12 tcode --session=00000001\n"),
        ),
        (
            &[
                "display-message",
                "-p",
                "-t",
                "%12",
                "#{pane_id} #{window_id} #{session_name}",
            ],
            Ok("%12 @7 work\n"),
        ),
        (&["switch-client", "-t", "work"], Ok("")),
        (&["select-window", "-t", "@7"], Ok("")),
    ]);
    switch_tmux_with(&session, Some("/test/tmux/default,12345,0"), |args| {
        stub.query(args)
    })?;
    stub.finish();
    Ok(())
}
