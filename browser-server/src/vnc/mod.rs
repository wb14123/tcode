use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use headless_chrome::protocol::cdp;
use headless_chrome::protocol::cdp::types::Method;
use headless_chrome::{Browser, LaunchOptions};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use nix::unistd::Pid;
use tungstenite::Message;
use url::{Host, Url};

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const NOVNC_ROOT: &str = "/usr/share/novnc";

#[derive(Debug, Clone, Copy)]
pub struct VncOptions {
    pub bind_host: Ipv4Addr,
    pub port: u16,
    pub width: u32,
    pub height: u32,
}

impl VncOptions {
    fn validate(&self) -> Result<()> {
        if self.port == 0 {
            bail!("The VNC web UI port must be greater than zero");
        }
        if !(1..=8192).contains(&self.width) || !(1..=8192).contains(&self.height) {
            bail!("The VNC width and height must each be between 1 and 8192");
        }
        Ok(())
    }
}

pub(crate) fn lowest_free_display(mut is_taken: impl FnMut(u32) -> bool) -> Option<u32> {
    (10..=99).find(|number| !is_taken(*number))
}

fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to inspect X display path {path:?}"))
        }
    }
}

fn allocate_display() -> Result<u32> {
    let mut busy = Vec::new();
    let mut busy_paths = Vec::new();
    for number in 10..=99 {
        let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
        if path_entry_exists(&lock)? || path_entry_exists(&socket)? {
            busy.push(number);
            busy_paths.push(format!(":{number}: {lock:?}, {socket:?}"));
        }
    }
    lowest_free_display(|number| busy.contains(&number)).with_context(|| {
        format!(
            "No free X display in 10..=99. Busy display lock and socket paths: {}",
            busy_paths.join("; ")
        )
    })
}

pub(crate) fn xvfb_args(display: &str, width: u32, height: u32) -> Vec<String> {
    vec![
        display.to_owned(),
        "-screen".to_owned(),
        "0".to_owned(),
        format!("{width}x{height}x24"),
        "-nolisten".to_owned(),
        "tcp".to_owned(),
    ]
}

pub(crate) fn x11vnc_args(display: &str, port: u16) -> Vec<String> {
    vec![
        "-display".to_owned(),
        display.to_owned(),
        "-rfbport".to_owned(),
        port.to_string(),
        "-localhost".to_owned(),
        "-nopw".to_owned(),
        "-forever".to_owned(),
        "-shared".to_owned(),
        "-noxdamage".to_owned(),
        "-quiet".to_owned(),
    ]
}

pub(crate) fn websockify_args(options: &VncOptions, rfb_port: u16) -> Vec<String> {
    vec![
        format!("--web={NOVNC_ROOT}"),
        format!("{}:{}", options.bind_host, options.port),
        format!("127.0.0.1:{rfb_port}"),
    ]
}

fn display_host(bind_host: Ipv4Addr) -> Ipv4Addr {
    if bind_host.is_unspecified() {
        Ipv4Addr::LOCALHOST
    } else {
        bind_host
    }
}

pub(crate) fn vnc_url(options: &VncOptions) -> String {
    format!(
        "http://{}:{}/vnc.html?autoconnect=true&resize=scale&path=websockify",
        display_host(options.bind_host),
        options.port
    )
}

fn allocate_rfb_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .context("Failed to allocate a loopback RFB port")?;
    Ok(listener
        .local_addr()
        .context("Failed to read the allocated RFB port")?
        .port())
}

fn port_ready(address: SocketAddrV4) -> bool {
    TcpStream::connect_timeout(&address.into(), Duration::from_millis(100)).is_ok()
}

pub(crate) fn proc_stat_has_live_group_member(stat: &[u8], pgid: Pid) -> Result<bool> {
    const STATE_FIELD: usize = 3;
    const GROUP_FIELD: usize = 5;
    const THREADS_FIELD: usize = 20;

    // The comm field can contain parentheses, spaces, and non-UTF-8 bytes.
    let comm_end = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .context("The process stat record has no comm delimiter")?;
    let fields: Vec<_> = stat[comm_end + 1..]
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .collect();
    let group = fields
        .get(GROUP_FIELD - STATE_FIELD)
        .context("The process stat record has no process group")?;
    let group: i32 = std::str::from_utf8(group)
        .context("The process group field is not UTF-8")?
        .parse()
        .context("Invalid process group field")?;
    if group != pgid.as_raw() {
        return Ok(false);
    }
    let state = fields
        .first()
        .context("The process stat record has no state")?;
    if state.len() != 1 {
        bail!("Invalid process state field");
    }
    let threads = fields
        .get(THREADS_FIELD - STATE_FIELD)
        .context("The process stat record has no thread count")?;
    let threads: usize = std::str::from_utf8(threads)
        .context("The process thread count is not UTF-8")?
        .parse()
        .context("Invalid process thread count")?;
    Ok(!matches!(state[0], b'Z' | b'X' | b'x') || threads > 1)
}

pub(crate) fn validate_proc_group_view(
    mountinfo: &[u8],
    status: &[u8],
    process_id: u32,
) -> Result<()> {
    let mut proc_mounts = 0;
    for line in mountinfo
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let fields: Vec<_> = line
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty())
            .collect();
        let mountpoint = fields.get(4).context("Invalid proc mountinfo record")?;
        if let Some(suffix) = mountpoint.strip_prefix(b"/proc/")
            && let Some(component) = suffix.split(|byte| *byte == b'/').next()
            && !component.is_empty()
            && component.iter().all(u8::is_ascii_digit)
        {
            bail!("A process directory under /proc is covered by another mount");
        }
        if *mountpoint != b"/proc" {
            continue;
        }
        proc_mounts += 1;
        let separator = fields
            .iter()
            .position(|field| *field == b"-")
            .context("Invalid proc mountinfo separator")?;
        if fields.get(3).copied() != Some(b"/".as_slice())
            || fields.get(separator + 1).copied() != Some(b"proc".as_slice())
        {
            bail!("Group liveness requires a complete procfs mount at /proc");
        }
        let options = fields
            .get(separator + 3)
            .context("The procfs mount has no options")?;
        if fields
            .get(5)
            .context("The procfs mount has no mount options")?
            .split(|byte| *byte == b',')
            .chain(options.split(|byte| *byte == b','))
            .any(|option| option.starts_with(b"hidepid=") && option != b"hidepid=0")
        {
            bail!("The procfs mount hides processes");
        }
    }
    if proc_mounts != 1 {
        bail!("Group liveness requires one complete procfs mount at /proc");
    }
    let namespace_pids: Vec<_> = status
        .split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(b"NSpid:"))
        .context("The procfs process status has no namespace PID list")?
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty())
        .collect();
    if namespace_pids.len() != 1
        || std::str::from_utf8(namespace_pids[0])?.parse::<u32>()? != process_id
    {
        bail!("The procfs PID namespace does not match the helper PID namespace");
    }
    Ok(())
}

fn group_has_live_members(pgid: Pid, deadline: Instant) -> Result<bool> {
    for entry in fs::read_dir("/proc").context("Failed to list Linux processes")? {
        if Instant::now() >= deadline {
            return Ok(true);
        }
        let entry = entry.context("Failed to read a Linux process entry")?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let path = entry.path().join("stat");
        let stat = match fs::read(&path) {
            Ok(stat) => stat,
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    || error.raw_os_error() == Some(nix::libc::ESRCH) =>
            {
                continue;
            }
            Err(error) => return Err(error).with_context(|| format!("Failed to read {path:?}")),
        };
        if proc_stat_has_live_group_member(&stat, pgid)
            .with_context(|| format!("Failed to inspect {path:?}"))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct HelperProcess {
    name: &'static str,
    child: Child,
    pgid: Pid,
    log_path: PathBuf,
}

impl HelperProcess {
    fn leader_status(&self) -> nix::Result<WaitStatus> {
        waitid(
            Id::Pid(self.pgid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
        )
    }

    fn owned_leader_status(&self) -> Result<WaitStatus> {
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            match self.leader_status() {
                Ok(status) => return Ok(status),
                Err(Errno::EINTR) if Instant::now() < deadline => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Cannot confirm ownership of {} group {}. Log: {:?}",
                            self.name, self.pgid, self.log_path
                        )
                    });
                }
            }
        }
    }

    fn check_running(&self) -> Result<()> {
        match self.leader_status() {
            Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => Ok(()),
            Ok(status) => bail!(
                "{} exited unexpectedly ({status:?}). Log: {:?}",
                self.name,
                self.log_path
            ),
            Err(error) => Err(error).with_context(|| {
                format!("Failed to check {}. Log: {:?}", self.name, self.log_path)
            }),
        }
    }

    fn signal_group(&self, signal: Signal) -> Result<()> {
        match killpg(self.pgid, signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(error).with_context(|| {
                format!(
                    "Failed to send {signal:?} to {} group {}",
                    self.name, self.pgid
                )
            }),
        }
    }

    fn wait_for_group_exit(&self) -> Result<()> {
        let deadline = Instant::now() + STOP_TIMEOUT;
        let result: Result<()> = (|| {
            validate_proc_group_view(
                &fs::read("/proc/thread-self/mountinfo")
                    .context("Failed to read procfs mount options")?,
                &fs::read("/proc/self/status")
                    .context("Failed to read the procfs PID namespace")?,
                std::process::id(),
            )?;
            loop {
                if !group_has_live_members(self.pgid, deadline)? {
                    return Ok(());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(());
                }
                std::thread::sleep(POLL_INTERVAL.min(remaining));
            }
        })();
        if result.is_err() {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        result.with_context(|| {
            format!(
                "Failed to inspect {} group {} liveness",
                self.name, self.pgid
            )
        })
    }

    fn stop(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        let status = self.owned_leader_status()?;
        if status != WaitStatus::StillAlive {
            errors.push(format!("The helper exited before shutdown ({status:?})"));
        }
        if let Err(error) = self.signal_group(Signal::SIGTERM) {
            errors.push(format!("{error:#}"));
        }
        // Keep the leader's PID reserved until all group signaling is complete.
        if let Err(error) = self.wait_for_group_exit() {
            errors.push(format!("{error:#}"));
        }
        if let Err(error) = self.owned_leader_status() {
            errors.push(format!("{error:#}"));
        } else {
            if let Err(error) = self.signal_group(Signal::SIGKILL) {
                errors.push(format!("{error:#}"));
                if let Err(error) = self.child.kill() {
                    errors.push(format!("Failed to kill the group leader: {error}"));
                }
            }
            if let Err(error) = self.child.wait() {
                errors.push(format!("Failed to reap the group leader: {error}"));
            }
        }
        if !errors.is_empty() {
            bail!(
                "Failed to stop {}: {}. Log: {:?}",
                self.name,
                errors.join("; "),
                self.log_path
            );
        }
        Ok(())
    }
}

pub(crate) struct VncSession {
    display: String,
    log_dir: PathBuf,
    helpers: Vec<HelperProcess>,
    remove_logs: bool,
}

impl VncSession {
    pub(crate) fn new(display_number: u32, log_dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&log_dir)
            .with_context(|| format!("Failed to create VNC log directory {log_dir:?}"))?;
        Ok(Self {
            display: format!(":{display_number}"),
            log_dir,
            helpers: Vec::new(),
            remove_logs: false,
        })
    }

    pub(crate) fn start(options: &VncOptions) -> Result<Self> {
        if !cfg!(target_os = "linux") {
            bail!("VNC browser sessions require Linux");
        }
        options.validate()?;
        let display_number = allocate_display()?;
        let log_dir = dirs::home_dir()
            .context("Failed to find the home directory for VNC logs")?
            .join(".tcode/vnc")
            .join(display_number.to_string());
        let mut session = Self::new(display_number, log_dir)?;
        session.start_helpers(options).with_context(|| {
            format!("VNC startup failed. Logs retained at {:?}", session.log_dir)
        })?;
        session.remove_logs_on_drop()?;
        Ok(session)
    }

    fn start_helpers(&mut self, options: &VncOptions) -> Result<()> {
        let web_log = self.log_dir.join("websockify.log");
        let novnc_page = Path::new(NOVNC_ROOT).join("vnc.html");
        if !novnc_page.is_file() {
            bail!(
                "The noVNC page {novnc_page:?} is missing. Install the novnc package. \
                 websockify log: {web_log:?}"
            );
        }
        let port_check =
            TcpListener::bind((options.bind_host, options.port)).with_context(|| {
                format!(
                    "Cannot bind the VNC web UI to {}:{}. The port may be in use. \
                 websockify log: {web_log:?}",
                    options.bind_host, options.port
                )
            })?;
        drop(port_check);

        self.spawn_helper(
            "Xvfb",
            &xvfb_args(&self.display, options.width, options.height),
        )?;
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{}", &self.display[1..]));
        self.wait_ready("Xvfb", || {
            socket
                .try_exists()
                .with_context(|| format!("Failed to inspect X socket {socket:?}"))
        })?;

        self.spawn_helper("openbox", &[])?;
        let rfb_port = allocate_rfb_port()
            .with_context(|| format!("x11vnc log: {:?}", self.log_dir.join("x11vnc.log")))?;
        self.spawn_helper("x11vnc", &x11vnc_args(&self.display, rfb_port))?;
        let rfb_address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, rfb_port);
        self.wait_ready("x11vnc", || Ok(port_ready(rfb_address)))?;

        self.spawn_helper("websockify", &websockify_args(options, rfb_port))?;
        let web_address = SocketAddrV4::new(display_host(options.bind_host), options.port);
        self.wait_ready("websockify", || Ok(port_ready(web_address)))?;
        Ok(())
    }

    pub(crate) fn spawn_helper(&mut self, name: &'static str, args: &[String]) -> Result<u32> {
        let log_path = self.log_dir.join(format!("{name}.log"));
        let log = File::create(&log_path)
            .with_context(|| format!("Failed to create {name} log {log_path:?}"))?;
        let stderr = log
            .try_clone()
            .with_context(|| format!("Failed to clone {name} log {log_path:?}"))?;
        let mut child = Command::new(name)
            .args(args)
            .env("DISPLAY", &self.display)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            // Keep terminal Ctrl+C for the owner so it can stop Chromium first.
            .process_group(0)
            .spawn()
            .with_context(|| {
                format!("Failed to start {name}. Check that it is on PATH. Log: {log_path:?}")
            })?;
        let pid = child.id();
        let pgid = match i32::try_from(pid) {
            Ok(pid) if pid > 0 => Pid::from_raw(pid),
            result => {
                if let Err(error) = child.kill() {
                    tracing::warn!("Failed to stop {name} after invalid process ID: {error}");
                }
                if let Err(error) = child.wait() {
                    tracing::warn!("Failed to reap {name} after invalid process ID: {error}");
                }
                bail!("Invalid {name} group leader ID {pid}: {result:?}. Log: {log_path:?}");
            }
        };
        self.helpers.push(HelperProcess {
            name,
            child,
            pgid,
            log_path,
        });
        Ok(pid)
    }

    fn check_running(&mut self) -> Result<()> {
        for helper in &mut self.helpers {
            helper.check_running()?;
        }
        Ok(())
    }

    pub(crate) fn wait_ready(
        &mut self,
        name: &'static str,
        mut is_ready: impl FnMut() -> Result<bool>,
    ) -> Result<()> {
        let log_path = self.log_dir.join(format!("{name}.log"));
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            self.check_running()?;
            if is_ready()
                .with_context(|| format!("Failed to check {name} readiness. Log: {log_path:?}"))?
            {
                self.check_running()?;
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("Timed out waiting for {name} to become ready. Log: {log_path:?}");
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    pub(crate) fn remove_logs_on_drop(&mut self) -> Result<()> {
        self.remove_logs = false;
        self.check_running()?;
        self.remove_logs = true;
        Ok(())
    }
}

impl Drop for VncSession {
    fn drop(&mut self) {
        for helper in self.helpers.iter_mut().rev() {
            if let Err(error) = helper.stop() {
                tracing::warn!("{error:#}");
                self.remove_logs = false;
            }
        }
        if self.remove_logs {
            if let Err(error) = fs::remove_dir_all(&self.log_dir) {
                tracing::warn!("Failed to remove VNC logs at {:?}: {error}", self.log_dir);
            }
        } else {
            tracing::warn!("VNC logs retained at {:?}", self.log_dir);
        }
    }
}

pub(crate) fn observe_chromium_exit(pid: Pid) -> Result<bool> {
    if pid.as_raw() <= 0 {
        bail!("Invalid Chromium child process ID: {pid}");
    }
    // Leave the child unreaped so its owner retains the PID until Browser is dropped.
    match waitid(
        Id::Pid(pid),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
    ) {
        Ok(WaitStatus::Exited(_, 0)) => Ok(true),
        Ok(WaitStatus::StillAlive) | Err(Errno::EINTR) => Ok(false),
        Ok(WaitStatus::Exited(_, status)) => {
            bail!("Chromium process {pid} exited with status {status}")
        }
        Ok(WaitStatus::Signaled(_, signal, _)) => {
            bail!("Chromium process {pid} was terminated by {signal:?}")
        }
        Ok(status) => bail!("Unexpected Chromium process {pid} state: {status:?}"),
        Err(Errno::ECHILD) => {
            bail!("Cannot observe Chromium process {pid}: it is no longer an owned child")
        }
        Err(error) => {
            Err(error).with_context(|| format!("Failed to observe Chromium process {pid}"))
        }
    }
}

pub(crate) fn wait_for_chromium_exit(pid: Pid, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if observe_chromium_exit(pid)? {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("Timed out after {timeout:?} waiting for Chromium process {pid} to exit");
        }
        std::thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

pub(crate) fn close_chromium_process(
    pid: Pid,
    timeout: Duration,
    request_close: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if observe_chromium_exit(pid)? {
        return Ok(());
    }
    let close_result = request_close();
    let exit_result = wait_for_chromium_exit(pid, timeout);
    match (close_result, exit_result) {
        (Ok(()), result) => result,
        (Err(error), Ok(())) => {
            tracing::debug!("Chromium exited normally after its close request failed: {error:#}");
            Ok(())
        }
        (Err(close_error), Err(exit_error)) => Err(exit_error)
            .with_context(|| format!("The Chromium close request also failed: {close_error:#}")),
    }
}

fn time_remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            "The Chromium close request deadline expired",
        ));
    }
    Ok(remaining)
}

#[derive(Debug)]
struct DeadlineStream {
    stream: TcpStream,
    deadline: Instant,
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(time_remaining(self.deadline)?))?;
        self.stream.read(buffer)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream
            .set_write_timeout(Some(time_remaining(self.deadline)?))?;
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream
            .set_write_timeout(Some(time_remaining(self.deadline)?))?;
        self.stream.flush()
    }
}

pub(crate) fn request_chromium_close(ws_url: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let url = Url::parse(ws_url).context("Invalid Chromium browser WebSocket URL")?;
    if url.scheme() != "ws" {
        bail!("The local Chromium debugging endpoint must use ws://");
    }
    let host = match url.host() {
        Some(Host::Ipv4(address)) => IpAddr::V4(address),
        Some(Host::Ipv6(address)) => IpAddr::V6(address),
        Some(Host::Domain("localhost")) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        _ => bail!("The Chromium debugging endpoint must use an IP address or localhost"),
    };
    let port = url
        .port_or_known_default()
        .context("The Chromium debugging endpoint has no port")?;
    let stream =
        TcpStream::connect_timeout(&SocketAddr::new(host, port), time_remaining(deadline)?)
            .context("Failed to connect to Chromium for graceful shutdown")?;
    let (mut socket, _) = tungstenite::client(url.as_str(), DeadlineStream { stream, deadline })
        .map_err(|error| anyhow::anyhow!("The Chromium WebSocket handshake failed: {error}"))?;
    let request = serde_json::to_string(&cdp::Browser::Close(None).to_method_call(1))?;
    socket
        .send(Message::Text(request.into()))
        .context("Failed to send the Chromium close request")?;
    loop {
        time_remaining(deadline)?;
        match socket
            .read()
            .context("Failed to read the Chromium close response")?
        {
            Message::Text(text) => {
                let response: serde_json::Value =
                    serde_json::from_str(&text).context("Invalid Chromium close response JSON")?;
                if response.get("id").and_then(serde_json::Value::as_u64) != Some(1) {
                    continue;
                }
                if let Some(error) = response.get("error") {
                    bail!("Chromium rejected the close request: {error}");
                }
                if response.get("result").is_none() {
                    bail!("The Chromium close response has no result");
                }
                return Ok(());
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => bail!("Chromium closed the WebSocket before its close response"),
            other => bail!("Unexpected Chromium close response: {other:?}"),
        }
    }
}

fn close_chromium(browser: &Browser) -> Result<()> {
    let process_id = browser
        .get_process_id()
        .context("The VNC Chromium instance has no owned child process")?;
    let pid =
        Pid::from_raw(i32::try_from(process_id).context("Chromium process ID is out of range")?);
    close_chromium_process(pid, STOP_TIMEOUT, || {
        request_chromium_close(&browser.get_ws_url(), STOP_TIMEOUT)
    })
}

pub(crate) fn interrupt_signal() -> Result<tokio::signal::unix::Signal> {
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("Failed to register the Ctrl+C handler")
}

/// Launch a headed Chromium on a virtual display and wait for Ctrl+C.
pub async fn launch_interactive_vnc(options: VncOptions) -> Result<()> {
    let mut interrupt = interrupt_signal()?;
    let profile_dir = crate::browser::prepare_profile(&crate::browser::chrome_data_dir())?;
    let mut vnc_session = VncSession::start(&options)?;
    vnc_session.remove_logs = false;
    let launch_options = LaunchOptions {
        headless: false,
        user_data_dir: Some(profile_dir),
        process_envs: Some(HashMap::from([(
            "DISPLAY".to_owned(),
            vnc_session.display.clone(),
        )])),
        window_size: Some((options.width, options.height)),
        ..LaunchOptions::default()
    };
    let browser = Browser::new(launch_options).with_context(|| {
        format!(
            "Failed to start Chromium for the VNC session. Logs retained at {:?}",
            vnc_session.log_dir
        )
    })?;
    let result: Result<()> = async {
        vnc_session.check_running()?;
        println!("VNC web UI: {}", vnc_url(&options));
        println!(
            "The VNC web UI has no authentication. It listens on {}:{}.",
            options.bind_host, options.port
        );
        if !options.bind_host.is_loopback() {
            println!(
                "WARNING: The VNC web UI is bound to a non-loopback address. \
                 Anyone who can reach it can control the browser and its logged-in accounts."
            );
        }
        println!("Stop the session with Ctrl+C when configuration is complete.");
        interrupt
            .recv()
            .await
            .context("The Ctrl+C signal listener closed")?;
        Ok(())
    }
    .await;
    let shutdown_result = close_chromium(&browser);
    drop(browser);
    let result = match (result, shutdown_result) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(session_error), Err(shutdown_error)) => Err(session_error)
            .with_context(|| format!("Chromium shutdown also failed: {shutdown_error:#}")),
    };
    let result = result
        .and_then(|()| vnc_session.remove_logs_on_drop())
        .with_context(|| {
            format!(
                "VNC session failed. Logs retained at {:?}",
                vnc_session.log_dir
            )
        });
    drop(vnc_session);
    result?;
    println!("Exiting. Your session data has been saved.");
    Ok(())
}
