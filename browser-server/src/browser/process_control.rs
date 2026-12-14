use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use headless_chrome::protocol::cdp;
use headless_chrome::protocol::cdp::types::Method;
use nix::errno::Errno;
use nix::sys::wait::WaitStatus;
use nix::unistd::Pid;
use tungstenite::Message;
use url::{Host, Url};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Read a child process status without reaping the child.
///
/// `nix::sys::wait::waitid` is not exposed on Apple targets, so those call the
/// libc function directly and decode `siginfo_t` the same way nix does.
#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "haiku",
    all(target_os = "linux", not(target_env = "uclibc")),
))]
pub(crate) fn wait_for_child_no_reap(pid: Pid) -> nix::Result<WaitStatus> {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};

    waitid(
        Id::Pid(pid),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
    )
}

#[cfg(target_vendor = "apple")]
pub(crate) fn wait_for_child_no_reap(pid: Pid) -> nix::Result<WaitStatus> {
    use nix::libc;
    use nix::sys::signal::Signal;

    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid.as_raw() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if result == -1 {
        return Err(Errno::last());
    }
    // SAFETY: `waitid` filled `info` for a waitable child.
    unsafe {
        let child = info.si_pid();
        if child == 0 {
            return Ok(WaitStatus::StillAlive);
        }
        if info.si_signo != libc::SIGCHLD {
            return Err(Errno::EINVAL);
        }
        let child = Pid::from_raw(child);
        let status = info.si_status();
        match info.si_code {
            libc::CLD_EXITED => Ok(WaitStatus::Exited(child, status)),
            libc::CLD_KILLED | libc::CLD_DUMPED => Ok(WaitStatus::Signaled(
                child,
                Signal::try_from(status)?,
                info.si_code == libc::CLD_DUMPED,
            )),
            libc::CLD_STOPPED => Ok(WaitStatus::Stopped(child, Signal::try_from(status)?)),
            libc::CLD_CONTINUED => Ok(WaitStatus::Continued(child)),
            _ => Err(Errno::EINVAL),
        }
    }
}

pub(crate) fn observe_chromium_exit(pid: Pid) -> Result<bool> {
    if pid.as_raw() <= 0 {
        bail!("Invalid Chromium child process ID: {pid}");
    }
    // Leave the child unreaped so its owner retains the PID until Browser is dropped.
    match wait_for_child_no_reap(pid) {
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
