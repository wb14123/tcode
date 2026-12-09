use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use headless_chrome::{Browser, LaunchOptions, Tab};
use tracing::warn;

const WAIT_FOR_IDLE_JS: &str = include_str!("wait-for-idle.js");
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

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
    check_profile_lock_at(path)?;
    Ok(path.to_path_buf())
}

pub(crate) fn check_profile_lock_at(path: &Path) -> Result<()> {
    let lock_file = path.join("SingletonLock");
    match std::fs::symlink_metadata(&lock_file) {
        Ok(_) => anyhow::bail!(
            "Chrome profile is already locked by another process ({lock_file:?}). \
             Stop the other browser-server instance or remove the lock file, then retry."
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("Failed to check Chrome profile lock {lock_file:?}"))
        }
    }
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
    // SAFETY: Remove LD_PRELOAD to bypass proxychains4 - Chrome's multi-process architecture
    // doesn't work with proxychains4's LD_PRELOAD interception.
    unsafe { std::env::remove_var("LD_PRELOAD") };

    let data_dir = prepare_profile(&chrome_data_dir())?;

    let launch_options = LaunchOptions {
        user_data_dir: Some(data_dir),
        headless: true,
        idle_browser_timeout: Duration::from_secs(600),
        ..LaunchOptions::default()
    };
    Browser::new(launch_options)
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
                    state.browser.take();
                    CHECKER_RUNNING.store(false, Ordering::SeqCst);
                    return;
                }
            }
        });
    }
}

/// Explicitly shut down the shared browser, killing the Chrome process.
/// Call this before process exit to prevent orphaned Chrome processes,
/// since Rust does not run destructors on statics.
pub fn shutdown_browser() {
    {
        let mut state = BROWSER_STATE.lock();
        state.browser.take();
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
        let browser = state
            .browser
            .as_ref()
            .expect("browser was just ensured above");
        let tab = match browser.new_tab() {
            Ok(tab) => tab,
            Err(_) => {
                state.browser.take();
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
