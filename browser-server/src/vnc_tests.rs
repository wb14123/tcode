use std::cell::Cell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::sys::prctl::set_child_subreaper;
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid};
use nix::unistd::Pid;
use tungstenite::Message;

use crate::browser::process_control::{
    close_chromium_process, observe_chromium_exit, request_chromium_close, wait_for_chromium_exit,
};
use crate::vnc::{
    VncOptions, VncSession, interrupt_signal, lowest_free_display, proc_stat_has_live_group_member,
    validate_proc_group_view, vnc_url, websockify_args, x11vnc_args, xvfb_args,
};

pub(crate) struct TestDir(PathBuf);

impl TestDir {
    pub(crate) fn new() -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-tmp/vnc");
        fs::create_dir_all(&root)?;
        let dir = root.join(uuid::Uuid::new_v4().to_string());
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            tracing::warn!("Failed to remove test directory {:?}: {error}", self.0);
        }
    }
}

fn options(bind_host: Ipv4Addr) -> VncOptions {
    VncOptions {
        bind_host,
        port: 6080,
        width: 1440,
        height: 900,
    }
}

#[test]
fn lowest_free_display_uses_first_available_number() {
    assert_eq!(lowest_free_display(|_| false), Some(10));
    assert_eq!(lowest_free_display(|number| number < 13), Some(13));
    assert_eq!(lowest_free_display(|number| number != 99), Some(99));
}

#[test]
fn lowest_free_display_returns_none_when_all_are_taken() {
    assert_eq!(lowest_free_display(|_| true), None);
}

#[test]
fn xvfb_args_set_display_geometry_and_disable_tcp() {
    assert_eq!(
        xvfb_args(":17", 1440, 900),
        [":17", "-screen", "0", "1440x900x24", "-nolisten", "tcp"]
    );
}

#[test]
fn x11vnc_args_set_loopback_and_session_options() {
    assert_eq!(
        x11vnc_args(":17", 5901),
        [
            "-display",
            ":17",
            "-rfbport",
            "5901",
            "-localhost",
            "-nopw",
            "-forever",
            "-shared",
            "-noxdamage",
            "-quiet"
        ]
    );
}

#[test]
fn websockify_args_set_static_root_and_loopback_target() {
    assert_eq!(
        websockify_args(&options(Ipv4Addr::UNSPECIFIED), 5901),
        ["--web=/usr/share/novnc", "0.0.0.0:6080", "127.0.0.1:5901"]
    );
    assert_eq!(
        websockify_args(&options(Ipv4Addr::LOCALHOST), 5911),
        ["--web=/usr/share/novnc", "127.0.0.1:6080", "127.0.0.1:5911"]
    );
}

#[test]
fn vnc_url_uses_loopback_for_unspecified_bind() {
    assert_eq!(
        vnc_url(&options(Ipv4Addr::UNSPECIFIED)),
        "http://127.0.0.1:6080/vnc.html?autoconnect=true&resize=scale&path=websockify"
    );
}

#[test]
fn vnc_url_uses_specific_bind_address() {
    assert_eq!(
        vnc_url(&options(Ipv4Addr::new(192, 168, 1, 3))),
        "http://192.168.1.3:6080/vnc.html?autoconnect=true&resize=scale&path=websockify"
    );
}

fn assert_process_stopped(pid: u32) -> Result<()> {
    let pid = Pid::from_raw(i32::try_from(pid)?);
    assert_eq!(kill(pid, None), Err(Errno::ESRCH));
    Ok(())
}

#[test]
fn session_stops_helpers_and_removes_logs_on_success() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
    session.wait_ready("sleep", || Ok(true))?;
    session.remove_logs_on_drop()?;
    drop(session);
    assert_process_stopped(pid)?;
    assert!(!logs.exists());
    Ok(())
}

fn process_stat_fixture(comm: &[u8], state: u8, group: i32, threads: usize) -> Vec<u8> {
    let mut stat = b"123 (".to_vec();
    stat.extend_from_slice(comm);
    stat.extend_from_slice(
        format!(
            ") {} 1 {group} {} {threads}\n",
            char::from(state),
            ["0"; 14].join(" ")
        )
        .as_bytes(),
    );
    stat
}

#[test]
fn proc_stat_liveness_matches_the_process_group() -> Result<()> {
    let group = Pid::from_raw(123);
    for state in *b"RSDTI?" {
        let stat = process_stat_fixture(b"worker", state, 123, 1);
        assert!(proc_stat_has_live_group_member(&stat, group)?);
        assert!(!proc_stat_has_live_group_member(&stat, Pid::from_raw(456))?);
    }
    Ok(())
}

#[test]
fn proc_stat_liveness_excludes_dead_leaders_and_keeps_live_threads() -> Result<()> {
    let group = Pid::from_raw(123);
    for state in *b"ZXx" {
        assert!(!proc_stat_has_live_group_member(
            &process_stat_fixture(b"worker", state, 123, 1),
            group,
        )?);
        assert!(proc_stat_has_live_group_member(
            &process_stat_fixture(b"worker", state, 123, 2),
            group,
        )?);
    }
    Ok(())
}

#[test]
fn proc_stat_liveness_handles_raw_comm_bytes() -> Result<()> {
    let stat = process_stat_fixture(b"worker (name) \xff)", b'S', 123, 1);
    assert!(proc_stat_has_live_group_member(&stat, Pid::from_raw(123))?);
    Ok(())
}

#[test]
fn proc_stat_liveness_rejects_incomplete_records() {
    for stat in [
        b"123 worker S 1 123".as_slice(),
        b"123 (worker) S 1 invalid".as_slice(),
        b"123 (worker) S 1 123".as_slice(),
    ] {
        assert!(proc_stat_has_live_group_member(stat, Pid::from_raw(123)).is_err());
    }
}

#[test]
fn proc_group_view_accepts_a_complete_visible_procfs() -> Result<()> {
    for mount in [
        b"1 0 0:1 / /proc rw,nosuid - proc proc rw\n".as_slice(),
        b"1 0 0:1 / /proc rw,nosuid - proc proc rw,hidepid=0\n".as_slice(),
    ] {
        validate_proc_group_view(mount, b"Name:\ttcode\nNSpid:\t123\n", 123)?;
    }
    Ok(())
}

#[test]
fn proc_group_view_rejects_hidden_or_covered_processes() {
    for mount in [
        b"1 0 0:1 / /proc rw - proc proc rw,hidepid=2\n".as_slice(),
        b"1 0 0:1 / /proc rw - proc proc rw,hidepid=4\n".as_slice(),
        b"1 0 0:1 /123 /proc rw - proc proc rw\n".as_slice(),
        b"1 0 0:1 / /proc rw - tmpfs tmpfs rw\n".as_slice(),
        b"1 0 0:1 / /proc rw - proc proc rw\n2 1 0:2 / /proc/123/stat rw - tmpfs tmpfs rw\n"
            .as_slice(),
        b"1 0 0:1 / /proc rw - proc proc rw\n2 1 0:2 / /proc rw - proc proc rw\n".as_slice(),
    ] {
        assert!(validate_proc_group_view(mount, b"NSpid:\t123\n", 123).is_err());
    }
}

#[test]
fn proc_group_view_rejects_a_different_pid_namespace() {
    let mount = b"1 0 0:1 / /proc rw - proc proc rw\n";
    for status in [
        b"NSpid:\t12\t123\n".as_slice(),
        b"NSpid:\t124\n".as_slice(),
        b"Name:\ttcode\n".as_slice(),
    ] {
        assert!(validate_proc_group_view(mount, status, 123).is_err());
    }
}

#[test]
fn proc_group_view_rejects_incomplete_mountinfo() {
    for mount in [
        b"".as_slice(),
        b"1 0 0:1 / /proc\n".as_slice(),
        b"- proc x / /proc\n".as_slice(),
    ] {
        assert!(validate_proc_group_view(mount, b"NSpid:\t123\n", 123).is_err());
    }
}

#[test]
fn session_stops_normal_groups_before_the_grace_deadline() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    let pids: Vec<_> = (0..4)
        .map(|_| session.spawn_helper("sleep", &["60".to_owned()]))
        .collect::<Result<_>>()?;
    session.wait_ready("sleep", || Ok(true))?;
    session.remove_logs_on_drop()?;
    let start = Instant::now();
    drop(session);
    let elapsed = start.elapsed();
    for pid in pids {
        assert_process_stopped(pid)?;
    }
    assert!(!logs.exists());
    assert!(
        elapsed < Duration::from_secs(2),
        "Normal group cleanup took {elapsed:?}"
    );
    Ok(())
}

#[test]
fn session_retains_logs_and_stops_helpers_after_partial_startup_failure() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
    let error = session
        .spawn_helper("tcode-vnc-unavailable-test-helper", &[])
        .expect_err("the test helper must be absent");
    assert!(format!("{error:#}").contains("tcode-vnc-unavailable-test-helper.log"));
    drop(session);
    assert_process_stopped(pid)?;
    assert!(logs.join("sleep.log").is_file());
    assert!(logs.join("tcode-vnc-unavailable-test-helper.log").is_file());
    Ok(())
}

#[test]
fn readiness_reports_any_helper_that_exits_before_ready() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    session.spawn_helper("sh", &["-c".to_owned(), "exit 7".to_owned()])?;
    let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
    let error = session
        .wait_ready("sleep", || Ok(false))
        .expect_err("an exited helper must fail readiness");
    let message = format!("{error:#}");
    assert!(message.contains("sh exited unexpectedly"));
    assert!(message.contains("sh.log"));
    drop(session);
    assert_process_stopped(pid)?;
    assert!(logs.exists());
    Ok(())
}

#[test]
fn readiness_checks_helpers_after_the_probe() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs)?;
    let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
    let error = session
        .wait_ready("sleep", || {
            kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGKILL)?;
            std::thread::sleep(Duration::from_millis(100));
            Ok(true)
        })
        .expect_err("the probe must not hide a helper exit");
    assert!(format!("{error:#}").contains("sleep.log"));
    drop(session);
    assert_process_stopped(pid)?;
    Ok(())
}

#[test]
fn session_kills_a_helper_that_ignores_sigterm() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    let pid = session.spawn_helper(
        "sh",
        &[
            "-c".to_owned(),
            "trap '' TERM; printf 'ready\\n'; exec sleep 60".to_owned(),
        ],
    )?;
    session.wait_ready("sh", || {
        Ok(fs::read_to_string(logs.join("sh.log"))?.contains("ready"))
    })?;
    session.remove_logs_on_drop()?;
    drop(session);
    assert_process_stopped(pid)?;
    assert!(!logs.exists());
    Ok(())
}

struct AdoptedWorker(Option<Pid>);

impl Drop for AdoptedWorker {
    fn drop(&mut self) {
        let Some(pid) = self.0.take() else {
            return;
        };
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => {
                if let Err(error) = kill(pid, Signal::SIGKILL) {
                    tracing::warn!("Failed to kill the adopted test worker {pid}: {error}");
                }
                if let Err(error) = waitpid(pid, None) {
                    tracing::warn!("Failed to reap the adopted test worker {pid}: {error}");
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("Failed to check the adopted test worker {pid}: {error}"),
        }
    }
}

fn worker_exit_status(pid: Pid) -> Result<WaitStatus> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match waitid(
            Id::Pid(pid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
        ) {
            Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => {}
            Ok(status) => return Ok(status),
            Err(error) => return Err(error.into()),
        }
        if Instant::now() >= deadline {
            bail!("The forked worker {pid} survived helper group cleanup");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn helper_group_cleanup_stops_a_worker_after_its_leader_exits() -> Result<()> {
    const CHILD_ROOT: &str = "TCODE_VNC_GROUP_TEST_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        set_child_subreaper(true)?;
        let mut worker = AdoptedWorker(None);
        let logs = root.join("logs");
        let worker_file = root.join("worker-pid");
        let release_file = root.join("release-leader");
        let mut session = VncSession::new(10, logs.clone())?;
        let script = r#"
worker=
trap 'if [ -n "$worker" ]; then kill -KILL "$worker"; wait "$worker"; fi' EXIT
trap 'exit 1' TERM
sh -c 'trap "" TERM; printf "%s\n" "$$" > "$1"; exec sleep 60' worker "$1" &
worker=$!
while [ ! -f "$2" ]; do sleep 0.01; done
trap - EXIT TERM
exit 7
"#;
        let leader = session.spawn_helper(
            "sh",
            &[
                "-c".to_owned(),
                script.to_owned(),
                "vnc-group-test".to_owned(),
                worker_file
                    .to_str()
                    .context("Invalid worker path")?
                    .to_owned(),
                release_file
                    .to_str()
                    .context("Invalid release path")?
                    .to_owned(),
            ],
        )?;
        session.wait_ready("sh", || match fs::read_to_string(&worker_file) {
            Ok(text) => Ok(text.ends_with('\n')),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        })?;
        let pid = Pid::from_raw(fs::read_to_string(&worker_file)?.trim().parse()?);
        worker.0 = Some(pid);
        fs::write(&release_file, b"release")?;
        session
            .wait_ready("sh", || Ok(false))
            .expect_err("the leader must exit before group cleanup");
        assert_eq!(
            waitid(
                Id::Pid(Pid::from_raw(i32::try_from(leader)?)),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
            )?,
            WaitStatus::Exited(Pid::from_raw(i32::try_from(leader)?), 7)
        );
        let start = Instant::now();
        drop(session);
        assert!(start.elapsed() >= Duration::from_secs(5));
        assert_eq!(
            worker_exit_status(pid)?,
            WaitStatus::Signaled(pid, Signal::SIGKILL, false)
        );
        assert!(logs.join("sh.log").is_file());
        return Ok(());
    }

    let dir = TestDir::new()?;
    let mut child = FixtureChild(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "vnc_tests::helper_group_cleanup_stops_a_worker_after_its_leader_exits",
            ])
            .env(CHILD_ROOT, dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    let status = child.wait(Duration::from_secs(30))?;
    assert!(
        status.success(),
        "The helper group fixture failed: {status}"
    );
    Ok(())
}

#[test]
fn successful_cleanup_rejects_an_active_helper_exit() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
    session.wait_ready("sleep", || Ok(true))?;
    kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGTERM)?;
    session
        .wait_ready("sleep", || Ok(false))
        .expect_err("the helper must exit after SIGTERM");
    let error = session
        .remove_logs_on_drop()
        .expect_err("an active helper exit must prevent successful cleanup");
    assert!(format!("{error:#}").contains("sleep.log"));
    drop(session);
    assert_process_stopped(pid)?;
    assert!(logs.join("sleep.log").is_file());
    Ok(())
}

#[test]
fn drop_retains_logs_if_a_helper_exits_after_the_success_check() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let mut session = VncSession::new(10, logs.clone())?;
    let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
    session.remove_logs_on_drop()?;
    kill(Pid::from_raw(i32::try_from(pid)?), Signal::SIGTERM)?;
    session
        .wait_ready("sleep", || Ok(false))
        .expect_err("the helper must exit after SIGTERM");
    drop(session);
    assert_process_stopped(pid)?;
    assert!(logs.join("sleep.log").is_file());
    Ok(())
}

#[tokio::test]
async fn cancelling_a_startup_owner_stops_helpers_and_keeps_logs() -> Result<()> {
    let dir = TestDir::new()?;
    let logs = dir.path().join("logs");
    let child_logs = logs.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let owner = tokio::spawn(async move {
        let mut session = VncSession::new(10, child_logs)?;
        let pid = session.spawn_helper("sleep", &["60".to_owned()])?;
        started_tx
            .send(pid)
            .map_err(|_| anyhow::anyhow!("The startup observer closed"))?;
        std::future::pending::<()>().await;
        drop(session);
        Ok::<(), anyhow::Error>(())
    });
    let pid = started_rx.await?;
    owner.abort();
    assert!(
        owner
            .await
            .expect_err("the startup owner was aborted")
            .is_cancelled()
    );
    assert_process_stopped(pid)?;
    assert!(logs.join("sleep.log").is_file());
    Ok(())
}

fn wait_for_test_child(child: &mut Child, timeout: Duration) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            bail!("The test child did not stop within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct FixtureChild(Child);

impl FixtureChild {
    fn wait(&mut self, timeout: Duration) -> Result<std::process::ExitStatus> {
        wait_for_test_child(&mut self.0, timeout)
    }
}

impl Drop for FixtureChild {
    fn drop(&mut self) {
        // The fixture owns separate helper groups. Let its cleanup finish before files are removed.
        if let Err(error) = self.0.wait() {
            tracing::warn!("Failed to wait for fixture cleanup: {error}");
        }
    }
}

#[test]
fn fixture_guard_finishes_cleanup_after_a_parent_timeout() -> Result<()> {
    let dir = TestDir::new()?;
    let done = dir.path().join("fixture-done");
    let mut child = FixtureChild(
        Command::new("sh")
            .args(["-c", "read -r line; printf done > \"$1\"", "fixture"])
            .arg(&done)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?,
    );
    let result = child.wait(Duration::ZERO);
    drop(child.0.stdin.take());
    drop(child);
    assert!(result.is_err());
    assert_eq!(fs::read_to_string(done)?, "done");
    Ok(())
}

struct TestChild(Child);

impl TestChild {
    fn pid(&self) -> Result<Pid> {
        Ok(Pid::from_raw(i32::try_from(self.0.id())?))
    }

    fn wait(&mut self, timeout: Duration) -> Result<std::process::ExitStatus> {
        wait_for_test_child(&mut self.0, timeout)
    }

    fn request_exit(&mut self) -> Result<()> {
        self.0
            .stdin
            .as_mut()
            .context("The waiting child has no input pipe")?
            .write_all(b"close\n")?;
        Ok(())
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        match self.0.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => tracing::warn!("Failed to check the test child: {error}"),
        }
        if let Err(error) = self.0.kill() {
            tracing::warn!("Failed to kill the test child: {error}");
        }
        if let Err(error) = self.0.wait() {
            tracing::warn!("Failed to reap the test child: {error}");
        }
    }
}

fn waiting_child(exit_status: i32) -> Result<TestChild> {
    Ok(TestChild(
        Command::new("sh")
            .args(["-c", &format!("read -r line; exit {exit_status}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    ))
}

fn accept_test_stream(listener: TcpListener) -> Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                stream.set_write_timeout(Some(Duration::from_secs(2)))?;
                return Ok(stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        if Instant::now() >= deadline {
            bail!("The Chromium close test peer received no connection");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn accept_test_websocket(listener: TcpListener) -> Result<tungstenite::WebSocket<TcpStream>> {
    tungstenite::accept(accept_test_stream(listener)?)
        .map_err(|error| anyhow::anyhow!("The test WebSocket handshake failed: {error}"))
}

#[test]
fn chromium_close_request_bounds_a_peer_that_withholds_the_handshake() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let url = format!("ws://{}/devtools/browser/test", listener.local_addr()?);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || -> Result<()> {
        let _stream = accept_test_stream(listener)?;
        release_rx.recv_timeout(Duration::from_secs(4))?;
        Ok(())
    });
    let start = Instant::now();
    let result = request_chromium_close(&url, Duration::from_millis(100));
    let elapsed = start.elapsed();
    let released = release_tx.send(());
    let peer_result = peer
        .join()
        .map_err(|error| anyhow::anyhow!("Test peer panicked: {error:?}"))?;
    released?;
    peer_result?;
    let error = result.expect_err("a peer that withholds the handshake must time out");
    assert!(format!("{error:#}").contains("WebSocket handshake failed"));
    assert!(
        elapsed < Duration::from_secs(2),
        "Handshake took {elapsed:?}"
    );
    Ok(())
}

#[test]
fn chromium_close_request_uses_a_browser_level_cdp_message() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let url = format!("ws://{}/devtools/browser/test", listener.local_addr()?);
    let peer = std::thread::spawn(move || -> Result<()> {
        let mut socket = accept_test_websocket(listener)?;
        let request: serde_json::Value = serde_json::from_str(&socket.read()?.into_text()?)?;
        assert_eq!(
            request.get("method").and_then(serde_json::Value::as_str),
            Some("Browser.close")
        );
        assert_eq!(
            request.get("id").and_then(serde_json::Value::as_u64),
            Some(1)
        );
        assert!(request.get("sessionId").is_none());
        socket.send(Message::Ping(vec![1].into()))?;
        socket.send(Message::Text(
            r#"{"method":"Target.targetDestroyed","params":{}}"#.into(),
        ))?;
        socket.send(Message::Text(r#"{"id":1,"result":{}}"#.into()))?;
        Ok(())
    });
    let result = request_chromium_close(&url, Duration::from_secs(1));
    let peer_result = peer
        .join()
        .map_err(|error| anyhow::anyhow!("Test peer panicked: {error:?}"))?;
    result?;
    peer_result?;
    Ok(())
}

#[test]
fn chromium_close_request_bounds_a_peer_that_withholds_the_response() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let url = format!("ws://{}/devtools/browser/test", listener.local_addr()?);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let peer = std::thread::spawn(move || -> Result<()> {
        let mut socket = accept_test_websocket(listener)?;
        socket.read()?.into_text()?;
        release_rx.recv_timeout(Duration::from_secs(4))?;
        Ok(())
    });
    let start = Instant::now();
    let result = request_chromium_close(&url, Duration::from_millis(100));
    let elapsed = start.elapsed();
    let released = release_tx.send(());
    let peer_result = peer
        .join()
        .map_err(|error| anyhow::anyhow!("Test peer panicked: {error:?}"))?;
    released?;
    peer_result?;
    let error = result.expect_err("a peer that withholds the response must time out");
    assert!(format!("{error:#}").contains("Failed to read the Chromium close response"));
    assert!(
        elapsed < Duration::from_secs(2),
        "Response wait took {elapsed:?}"
    );
    Ok(())
}

#[test]
fn chromium_close_request_keeps_its_deadline_during_incoming_events() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let url = format!("ws://{}/devtools/browser/test", listener.local_addr()?);
    let peer = std::thread::spawn(move || -> Result<()> {
        let mut socket = accept_test_websocket(listener)?;
        socket.read()?.into_text()?;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            match socket.send(Message::Text(
                r#"{"method":"Target.targetDestroyed","params":{}}"#.into(),
            )) {
                Ok(()) => {}
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        bail!("The Chromium close client did not enforce its deadline");
    });
    let start = Instant::now();
    let result = request_chromium_close(&url, Duration::from_millis(100));
    let elapsed = start.elapsed();
    let peer_result = peer
        .join()
        .map_err(|error| anyhow::anyhow!("Test peer panicked: {error:?}"))?;
    assert!(result.is_err());
    assert!(
        elapsed < Duration::from_secs(2),
        "Event stream kept the request open for {elapsed:?}"
    );
    peer_result?;
    Ok(())
}

#[test]
fn chromium_close_request_reports_a_cdp_error() -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let url = format!("ws://{}/devtools/browser/test", listener.local_addr()?);
    let peer = std::thread::spawn(move || -> Result<()> {
        let mut socket = accept_test_websocket(listener)?;
        socket.read()?.into_text()?;
        socket.send(Message::Text(
            r#"{"id":1,"error":{"code":-1,"message":"close failed"}}"#.into(),
        ))?;
        Ok(())
    });
    let result = request_chromium_close(&url, Duration::from_secs(1));
    let peer_result = peer
        .join()
        .map_err(|error| anyhow::anyhow!("Test peer panicked: {error:?}"))?;
    peer_result?;
    let error = result.expect_err("a CDP error must fail the close request");
    assert!(format!("{error:#}").contains("close failed"));
    Ok(())
}

#[test]
fn chromium_exit_observation_leaves_the_child_for_its_owner() -> Result<()> {
    let mut child = waiting_child(0)?;
    let pid = child.pid()?;
    child.request_exit()?;
    wait_for_chromium_exit(pid, Duration::from_secs(1))?;
    assert!(observe_chromium_exit(pid)?);
    assert!(observe_chromium_exit(pid)?);
    assert!(child.0.wait()?.success());
    Ok(())
}

#[test]
fn chromium_closed_by_the_user_skips_the_close_request() -> Result<()> {
    let mut child = waiting_child(0)?;
    let pid = child.pid()?;
    child.request_exit()?;
    wait_for_chromium_exit(pid, Duration::from_secs(1))?;
    let requested = Cell::new(false);
    close_chromium_process(pid, Duration::from_secs(1), || {
        requested.set(true);
        bail!("An exited child must not receive another close request")
    })?;
    assert!(!requested.get());
    assert!(child.0.wait()?.success());
    Ok(())
}

#[test]
fn chromium_close_waits_for_normal_exit() -> Result<()> {
    let mut child = waiting_child(0)?;
    let pid = child.pid()?;
    close_chromium_process(pid, Duration::from_secs(1), || child.request_exit())?;
    assert!(child.0.wait()?.success());
    Ok(())
}

#[test]
fn chromium_close_accepts_normal_exit_after_a_transport_error() -> Result<()> {
    let mut child = waiting_child(0)?;
    let pid = child.pid()?;
    close_chromium_process(pid, Duration::from_secs(1), || {
        child.request_exit()?;
        bail!("The close response connection closed")
    })?;
    assert!(child.0.wait()?.success());
    Ok(())
}

#[test]
fn chromium_close_reports_the_request_error_and_exit_timeout() -> Result<()> {
    let mut child = waiting_child(0)?;
    let error = close_chromium_process(child.pid()?, Duration::ZERO, || {
        bail!("The close request failed")
    })
    .expect_err("a failed close request must report the exit timeout");
    let message = format!("{error:#}");
    assert!(message.contains("The close request failed"));
    assert!(message.contains("Timed out"));
    assert!(child.0.try_wait()?.is_none());
    Ok(())
}

#[test]
fn chromium_close_reports_an_abnormal_exit() -> Result<()> {
    let mut child = waiting_child(7)?;
    let pid = child.pid()?;
    let error = close_chromium_process(pid, Duration::from_secs(1), || child.request_exit())
        .expect_err("an abnormal Chromium exit must fail shutdown");
    assert!(format!("{error:#}").contains("exited with status 7"));
    assert_eq!(child.0.wait()?.code(), Some(7));
    Ok(())
}

#[test]
fn chromium_already_exited_abnormally_keeps_its_error() -> Result<()> {
    let mut child = waiting_child(7)?;
    let pid = child.pid()?;
    child.request_exit()?;
    wait_for_chromium_exit(pid, Duration::from_secs(1))
        .expect_err("the child must exit abnormally");
    let requested = Cell::new(false);
    let error = close_chromium_process(pid, Duration::from_secs(1), || {
        requested.set(true);
        Ok(())
    })
    .expect_err("the existing abnormal exit must remain an error");
    assert!(format!("{error:#}").contains("exited with status 7"));
    assert!(!requested.get());
    assert_eq!(child.0.wait()?.code(), Some(7));
    Ok(())
}

#[test]
fn chromium_exit_wait_reports_a_signal_exit() -> Result<()> {
    let mut child = waiting_child(0)?;
    let pid = child.pid()?;
    kill(pid, Signal::SIGKILL)?;
    let error = wait_for_chromium_exit(pid, Duration::from_secs(1))
        .expect_err("a signal exit must fail shutdown");
    assert!(format!("{error:#}").contains("SIGKILL"));
    assert!(!child.0.wait()?.success());
    Ok(())
}

#[test]
fn chromium_exit_wait_stops_at_its_deadline() -> Result<()> {
    let mut child = waiting_child(0)?;
    let timeout = Duration::from_millis(20);
    let start = Instant::now();
    let error = wait_for_chromium_exit(child.pid()?, timeout)
        .expect_err("a running child must reach the exit deadline");
    assert!(format!("{error:#}").contains("Timed out"));
    assert!(start.elapsed() >= timeout);
    assert!(child.0.try_wait()?.is_none());
    Ok(())
}

#[test]
fn chromium_close_rejects_an_unowned_process() -> Result<()> {
    let requested = Cell::new(false);
    let pid = Pid::from_raw(i32::try_from(std::process::id())?);
    let error = close_chromium_process(pid, Duration::from_secs(1), || {
        requested.set(true);
        Ok(())
    })
    .expect_err("the current process cannot be its own child");
    assert!(format!("{error:#}").contains("no longer an owned child"));
    assert!(!requested.get());
    Ok(())
}

#[test]
fn chromium_exit_observation_rejects_nonpositive_process_ids() {
    for raw in [-1, 0] {
        let error = observe_chromium_exit(Pid::from_raw(raw))
            .expect_err("a child process ID must be positive");
        assert!(format!("{error:#}").contains("Invalid Chromium child process ID"));
    }
}

fn wait_for_test_file(path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.is_file() {
        if Instant::now() >= deadline {
            bail!("Timed out waiting for test file {path:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn ctrl_c_during_synchronous_startup_keeps_cleanup_owned() -> Result<()> {
    const CHILD_ROOT: &str = "TCODE_VNC_INTERRUPT_TEST_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut interrupt = interrupt_signal()?;
                let mut session = VncSession::new(10, root.join("logs"))?;
                fs::write(root.join("ready"), b"ready")?;
                wait_for_test_file(&root.join("resume"))?;
                tokio::time::timeout(Duration::from_secs(5), interrupt.recv())
                    .await
                    .context("The startup interrupt was lost")?
                    .context("The startup interrupt listener closed")?;
                session.remove_logs_on_drop()?;
                drop(session);
                Ok(())
            });
    }

    let dir = TestDir::new()?;
    let mut child = TestChild(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "vnc_tests::ctrl_c_during_synchronous_startup_keeps_cleanup_owned",
            ])
            .env(CHILD_ROOT, dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    wait_for_test_file(&dir.path().join("ready"))?;
    kill(Pid::from_raw(i32::try_from(child.0.id())?), Signal::SIGINT)?;
    fs::write(dir.path().join("resume"), b"resume")?;
    let status = child.wait(Duration::from_secs(10))?;
    assert!(status.success(), "The startup child failed: {status}");
    assert!(!dir.path().join("logs").exists());
    Ok(())
}

#[test]
#[ignore = "requires Xvfb, openbox, x11vnc, websockify, and novnc"]
fn vnc_stack_smoke() -> Result<()> {
    const CHILD_HOME: &str = "TCODE_VNC_SMOKE_CHILD_HOME";
    let Some(home) = std::env::var_os(CHILD_HOME) else {
        let dir = TestDir::new()?;
        let home = dir.path().join("home");
        fs::create_dir_all(&home)?;
        let mut child = FixtureChild(
            Command::new(std::env::current_exe()?)
                .args(["--exact", "vnc_tests::vnc_stack_smoke", "--ignored"])
                .env("HOME", &home)
                .env(CHILD_HOME, &home)
                .stdin(Stdio::null())
                .spawn()?,
        );
        let status = child.wait(Duration::from_secs(90))?;
        assert!(status.success(), "The VNC smoke child failed: {status}");
        return Ok(());
    };
    let home = PathBuf::from(home);
    assert_eq!(dirs::home_dir(), Some(home.clone()));
    let port_reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = port_reservation.local_addr()?.port();
    drop(port_reservation);
    let options = VncOptions {
        port,
        ..options(Ipv4Addr::LOCALHOST)
    };
    let session = VncSession::start(&options)?;
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"GET /vnc.html HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    reader
        .read_line(&mut status)
        .context("Failed to read the noVNC HTTP status")?;
    assert_eq!(status.split_whitespace().nth(1), Some("200"), "{status}");
    drop(reader);
    drop(session);
    assert!(fs::read_dir(home.join(".tcode/vnc"))?.next().is_none());
    Ok(())
}
