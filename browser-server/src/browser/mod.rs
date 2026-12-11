pub(crate) mod process_control;

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use headless_chrome::{Browser, LaunchOptions, Tab};
use nix::errno::Errno;
use nix::sys::signal::kill;
use nix::unistd::Pid;
use tracing::warn;

use self::process_control::{close_chromium_process, request_chromium_close};

const WAIT_FOR_IDLE_JS: &str = include_str!("wait-for-idle.js");
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const PROFILE_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Files that Chromium creates in its profile directory while it owns the profile.
const SINGLETON_ENTRIES: [&str; 3] = ["SingletonLock", "SingletonSocket", "SingletonCookie"];

/// State of the Chromium profile lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileLockState {
    /// No `SingletonLock` entry exists.
    Unlocked,
    /// An entry exists, but no live Chromium process owns it. It is safe to remove.
    Stale { reason: String },
    /// A live Chromium process uses this profile.
    Live { pid: u32 },
}

impl ProfileLockState {
    /// Return an error when a live Chromium process owns the profile.
    pub fn ensure_available(&self, profile: &Path) -> Result<()> {
        match self {
            Self::Live { pid } => bail!(
                "Chrome profile is locked by a live Chromium process (pid {pid}, profile {}). \
                 Stop that process, then retry.",
                profile.display()
            ),
            Self::Unlocked | Self::Stale { .. } => Ok(()),
        }
    }
}

/// Result of an identity check against the process that owns a lock entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockOwnerProbe {
    /// No process has this PID.
    Dead,
    /// A live process has this PID, but it is not Chromium for this profile.
    OtherProcess,
    /// A live Chromium process uses this profile.
    Chromium,
    /// The identity cannot be determined.
    Unknown,
}

/// Split a lock target of the form `<hostname>-<pid>`.
///
/// The split uses the last `-`, because a hostname can contain `-`.
pub(crate) fn parse_lock_target(target: &str) -> Option<(u32, &str)> {
    let (hostname, pid) = target.rsplit_once('-')?;
    let pid = pid.parse::<u32>().ok()?;
    Some((pid, hostname))
}

/// Decide the lock state from a symlink target and a process probe.
///
/// `target` is `None` when the lock entry is not a readable symlink target.
pub(crate) fn classify_lock_target(
    target: Option<&str>,
    probe: impl FnOnce(u32) -> LockOwnerProbe,
) -> ProfileLockState {
    let Some(target) = target else {
        return ProfileLockState::Stale {
            reason: "the lock entry is not a readable symlink".to_string(),
        };
    };
    let Some((pid, hostname)) = parse_lock_target(target) else {
        return ProfileLockState::Stale {
            reason: format!("the lock target {target:?} does not name an owner PID"),
        };
    };
    if pid == 0 || pid > i32::MAX as u32 {
        return ProfileLockState::Stale {
            reason: format!("the lock target {target:?} has an invalid owner PID"),
        };
    }
    match probe(pid) {
        LockOwnerProbe::Dead => ProfileLockState::Stale {
            reason: format!("owner pid {pid} on host {hostname} is not alive"),
        },
        LockOwnerProbe::OtherProcess => ProfileLockState::Stale {
            reason: format!("owner pid {pid} on host {hostname} is not a Chromium process"),
        },
        LockOwnerProbe::Chromium | LockOwnerProbe::Unknown => ProfileLockState::Live { pid },
    }
}

/// Check whether a process command line names a Chromium binary for `profile`.
///
/// The command line is NUL separated, as in `/proc/<pid>/cmdline`.
pub(crate) fn lock_owner_from_cmdline(cmdline: &[u8], profile: &Path) -> LockOwnerProbe {
    let Ok(cmdline) = std::str::from_utf8(cmdline) else {
        return LockOwnerProbe::Unknown;
    };
    let mut args = cmdline.split('\0');
    let Some(binary) = args.next() else {
        return LockOwnerProbe::OtherProcess;
    };
    let is_chromium = Path::new(binary)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains("chrom"));
    if !is_chromium {
        return LockOwnerProbe::OtherProcess;
    }
    if args.any(|arg| user_data_dir_matches(arg, profile)) {
        LockOwnerProbe::Chromium
    } else {
        LockOwnerProbe::OtherProcess
    }
}

/// Check whether one command line argument selects `profile` as the user data dir.
fn user_data_dir_matches(arg: &str, profile: &Path) -> bool {
    let Some(value) = arg.strip_prefix("--user-data-dir=") else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    let candidate = Path::new(value);
    if candidate == profile {
        return true;
    }
    match (candidate.canonicalize(), profile.canonicalize()) {
        (Ok(candidate), Ok(profile)) => candidate == profile,
        _ => false,
    }
}

/// Identify the process that owns a profile lock.
///
/// A live PID is checked against its command line where the process table is
/// readable. Other platforms have no such check, so a live PID is reported as an
/// unknown owner.
fn probe_lock_owner(pid: u32, profile: &Path) -> LockOwnerProbe {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return LockOwnerProbe::Unknown;
    };
    let pid = Pid::from_raw(raw_pid);
    match kill(pid, None) {
        Ok(()) | Err(Errno::EPERM) => {}
        Err(Errno::ESRCH) => return LockOwnerProbe::Dead,
        Err(error) => {
            tracing::warn!("Failed to probe process {pid}: {error}");
            return LockOwnerProbe::Unknown;
        }
    }
    if profile.to_str().is_none() {
        return LockOwnerProbe::Unknown;
    }
    let path = format!("/proc/{pid}/cmdline");
    match std::fs::read(&path) {
        Ok(cmdline) => lock_owner_from_cmdline(&cmdline, profile),
        Err(error) => {
            tracing::debug!("Failed to read {path}: {error}");
            LockOwnerProbe::Unknown
        }
    }
}

/// Classify the Chromium profile lock without changing the file system.
pub fn profile_lock_state(profile: &Path) -> Result<ProfileLockState> {
    let lock = profile.join("SingletonLock");
    let metadata = match std::fs::symlink_metadata(&lock) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProfileLockState::Unlocked);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to read the Chrome profile lock {lock:?}"));
        }
    };
    if !metadata.file_type().is_symlink() {
        return Ok(ProfileLockState::Stale {
            reason: "the lock entry is not a symlink".to_string(),
        });
    }
    let target = match std::fs::read_link(&lock) {
        Ok(target) => target.to_str().map(str::to_owned),
        Err(error) => {
            warn!("Failed to read the Chrome profile lock target {lock:?}: {error}");
            None
        }
    };
    Ok(classify_lock_target(target.as_deref(), |pid| {
        probe_lock_owner(pid, profile)
    }))
}

/// Remove the singleton files of a stale lock. Missing files are not an error.
fn remove_singleton_entries(profile: &Path) -> Result<()> {
    for name in SINGLETON_ENTRIES {
        let entry = profile.join(name);
        match std::fs::remove_file(&entry) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to remove the stale Chrome profile lock {entry:?}")
                });
            }
        }
    }
    Ok(())
}

struct BrowserState {
    browser: Option<Browser>,
    active_tabs: usize,
    last_activity: Instant,
    idle_timeout: Duration,
}

static BROWSER_STATE: LazyLock<Mutex<BrowserState>> = LazyLock::new(|| {
    Mutex::new(BrowserState {
        browser: None,
        active_tabs: 0,
        last_activity: Instant::now(),
        idle_timeout: DEFAULT_IDLE_TIMEOUT,
    })
});

static CHECKER_RUNNING: AtomicBool = AtomicBool::new(false);

/// Get the Chrome user data directory for persistent sessions.
///
/// When Chromium/Chrome is installed via snap, uses a snap-accessible path
/// because snap's AppArmor confinement blocks writes to `~/.tcode/`.
pub fn chrome_data_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    // Detect snap-installed browsers and use a path inside the snap's writable area.
    // Snap confinement only allows writes under ~/snap/<name>/.
    if let Ok(exe) = headless_chrome::browser::default_executable()
        && let Some(snap_name) = snap_name_from_exe(&exe)
    {
        return home
            .join("snap")
            .join(snap_name)
            .join("common")
            .join(".tcode-chrome");
    }

    home.join(".tcode").join("chrome")
}

pub(crate) fn prepare_profile(path: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("Failed to create Chrome profile directory {path:?}"))?;
    match profile_lock_state(path)? {
        ProfileLockState::Unlocked => {}
        ProfileLockState::Stale { reason } => {
            let lock = path.join("SingletonLock");
            warn!("Removing a stale Chrome profile lock ({lock:?}: {reason})");
            remove_singleton_entries(path)?;
        }
        state @ ProfileLockState::Live { .. } => {
            return state.ensure_available(path).map(|()| path.to_path_buf());
        }
    }
    Ok(path.to_path_buf())
}

/// Wait until no live Chromium process owns `profile`.
///
/// An unlocked profile and a stale lock both return `Ok`. The function does not
/// change the file system.
pub async fn wait_for_profile_release(profile: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match profile_lock_state(profile)? {
            ProfileLockState::Unlocked | ProfileLockState::Stale { .. } => return Ok(()),
            ProfileLockState::Live { .. } => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!(
                "The browser-server did not release the Chrome profile within {timeout:?}. \
                 If a browser-server runs on a custom --socket path, stop it manually \
                 (for example: pkill -f browser-server). Lock file: {}",
                profile.join("SingletonLock").display()
            );
        }
        tokio::time::sleep(PROFILE_RELEASE_POLL_INTERVAL.min(remaining)).await;
    }
}

/// Close the Chromium process of `browser` and wait for it to exit.
///
/// The singleton files are left in place. Chromium removes them during a clean
/// shutdown, and the next launch removes a leftover lock.
pub(crate) fn close_browser_gracefully(browser: &Browser) -> Result<()> {
    let process_id = browser
        .get_process_id()
        .context("The browser has no owned Chromium child process")?;
    let raw_pid = i32::try_from(process_id)
        .with_context(|| format!("The Chromium process ID {process_id} is out of range"))?;
    let pid = Pid::from_raw(raw_pid);
    close_chromium_process(pid, GRACEFUL_CLOSE_TIMEOUT, || {
        request_chromium_close(&browser.get_ws_url(), GRACEFUL_CLOSE_TIMEOUT)
            .with_context(|| format!("Failed to request the close of Chromium process {pid}"))
    })
    .context("Failed to close the Chromium browser")
}

/// Launch a headless browser that uses `profile` as its user data directory.
pub(crate) fn launch_browser(profile: &Path) -> Result<Browser> {
    // SAFETY: Remove LD_PRELOAD to bypass proxychains4 - Chrome's multi-process architecture
    // doesn't work with proxychains4's LD_PRELOAD interception.
    unsafe { std::env::remove_var("LD_PRELOAD") };

    let data_dir = prepare_profile(profile)?;

    let launch_options = LaunchOptions {
        user_data_dir: Some(data_dir),
        headless: true,
        idle_browser_timeout: Duration::from_secs(600),
        ..LaunchOptions::default()
    };
    Browser::new(launch_options)
}

/// Extract the snap package name from a binary path like
/// `/snap/bin/chromium` or `/snap/chromium/current/usr/bin/chromium`.
/// Returns `None` if the binary is not under `/snap/`.
fn snap_name_from_exe(exe: &std::path::Path) -> Option<&str> {
    let exe_str = exe.to_str()?;
    if !exe_str.starts_with("/snap/") {
        return None;
    }
    // "/snap/bin/chromium" -> Some("chromium")
    // "/snap/chromium/3087/usr/bin/chromium-browser" -> Some("chromium")
    let parts: Vec<&str> = exe_str.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if *part == "snap"
            && let Some(next) = parts.get(i + 1)
        {
            if *next == "bin" {
                return parts.get(i + 2).copied();
            }
            return Some(next);
        }
    }
    None
}

/// Configure the idle timeout for the shared browser.
/// Must be called before the first `open_tab` to take effect.
pub fn set_idle_timeout(timeout: Duration) {
    let mut state = BROWSER_STATE.lock();
    state.idle_timeout = timeout;
}

/// RAII guard that derefs to `Tab`. On drop, closes the tab and decrements
/// the active tab count in the shared browser state.
pub struct TabGuard {
    tab: Arc<Tab>,
}

impl Deref for TabGuard {
    type Target = Tab;
    fn deref(&self) -> &Tab {
        &self.tab
    }
}

impl Drop for TabGuard {
    fn drop(&mut self) {
        if let Err(e) = self.tab.close(false) {
            warn!("Failed to close tab: {e}");
        }
        let mut state = BROWSER_STATE.lock();
        state.active_tabs = state.active_tabs.saturating_sub(1);
        state.last_activity = Instant::now();
    }
}

fn create_browser() -> Result<Browser> {
    launch_browser(&chrome_data_dir())
}

fn ensure_checker_thread(idle_timeout: Duration) {
    if CHECKER_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let mut state = BROWSER_STATE.lock();
                if state.browser.is_none() {
                    CHECKER_RUNNING.store(false, Ordering::SeqCst);
                    return;
                }
                if state.active_tabs == 0 && state.last_activity.elapsed() >= idle_timeout {
                    let browser = state.browser.take();
                    CHECKER_RUNNING.store(false, Ordering::SeqCst);
                    // Close while the state lock is held, so no request starts a
                    // new browser before the old Chromium releases the profile.
                    if let Some(browser) = browser
                        && let Err(error) = close_browser_gracefully(&browser)
                    {
                        warn!("Failed to close the idle Chromium browser: {error:#}");
                    }
                    return;
                }
            }
        });
    }
}

/// Explicitly shut down the shared browser, closing the Chrome process.
/// Call this before process exit to prevent orphaned Chrome processes,
/// since Rust does not run destructors on statics.
pub fn shutdown_browser() {
    // Keep the state lock held during the close, so no request starts a new
    // browser before the old Chromium releases the profile.
    let mut state = BROWSER_STATE.lock();
    let Some(browser) = state.browser.take() else {
        return;
    };
    if let Err(error) = close_browser_gracefully(&browser) {
        warn!("Failed to close the Chromium browser on shutdown: {error:#}");
    }
}

/// Launch a visible (non-headless) Chrome with the persistent profile for the user
/// to log in to accounts. Blocks until the user presses Ctrl+C.
pub async fn launch_interactive() -> Result<()> {
    let data_dir = prepare_profile(&chrome_data_dir())?;

    println!(
        "Launching Chrome with persistent profile at: {}",
        data_dir.display()
    );
    println!("Log in to your accounts in the browser window that opens.");
    println!("When finished, close the browser window, then press Ctrl+C to exit.");
    println!();

    let launch_options = LaunchOptions {
        headless: false,
        user_data_dir: Some(data_dir),
        ..LaunchOptions::default()
    };

    // Keep the browser alive for the duration of this function; it is dropped
    // (and Chrome is killed if still running) when we return after Ctrl+C.
    let _browser = Browser::new(launch_options)?;

    tokio::signal::ctrl_c().await?;

    println!();
    println!("Exiting. Your session data has been saved.");
    Ok(())
}

/// Open a new tab in the shared browser, navigate to the URL, and wait for load.
///
/// Returns a `TabGuard` that derefs to `Tab`. When the guard is dropped, the tab
/// is closed and the active tab count is decremented. If the browser has crashed,
/// it is automatically restarted.
pub fn open_tab(url: &str) -> Result<TabGuard> {
    let tab = {
        let mut state = BROWSER_STATE.lock();

        // Ensure browser exists
        if state.browser.is_none() {
            state.browser = Some(create_browser()?);
        }

        // Try to open a new tab; if it fails, the browser may have crashed — restart once
        let new_tab = {
            let browser = state
                .browser
                .as_ref()
                .expect("browser was just ensured above");
            browser.new_tab()
        };
        let tab = match new_tab {
            Ok(tab) => tab,
            Err(error) => {
                warn!("Failed to open a tab, restarting the browser: {error}");
                // Close the failed browser before the new launch reads the profile lock.
                if let Some(browser) = state.browser.take()
                    && let Err(error) = close_browser_gracefully(&browser)
                {
                    warn!("Failed to close the failed Chromium browser: {error:#}");
                }
                state.browser = Some(create_browser()?);
                state
                    .browser
                    .as_ref()
                    .expect("browser was just created")
                    .new_tab()?
            }
        };

        state.active_tabs += 1;
        state.last_activity = Instant::now();
        ensure_checker_thread(state.idle_timeout);

        tab
        // Lock released here
    };

    // Override user-agent to avoid being blocked by sites that reject HeadlessChrome
    tracing::info!("open_tab: setting user-agent");
    tab.set_user_agent(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        None,
        None,
    )?;

    // Navigation happens outside the lock so parallel tabs can be created
    tracing::info!("open_tab: calling navigate_to");
    tab.navigate_to(url)?;
    tracing::info!("open_tab: calling wait_until_navigated");
    tab.wait_until_navigated()?;
    tracing::info!("open_tab: calling wait-for-idle");
    tab.evaluate(WAIT_FOR_IDLE_JS, true)?;
    tracing::info!("open_tab: navigation complete");

    Ok(TabGuard { tab })
}
