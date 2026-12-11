use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::{Arc, Barrier};

use anyhow::{Context, Result};

use crate::browser;
use crate::browser::{
    LockOwnerProbe, ProfileLockState, classify_lock_target, lock_owner_from_cmdline,
};
use crate::vnc_tests::TestDir;

fn write_lock_symlink(profile: &Path, target: &str) -> Result<()> {
    symlink(target, profile.join("SingletonLock"))?;
    Ok(())
}

/// Return the PID of a child that has exited and has been reaped.
fn dead_child_pid() -> Result<u32> {
    let mut child = std::process::Command::new("true").spawn()?;
    let pid = child.id();
    child.wait()?;
    Ok(pid)
}

#[test]
fn prepare_profile_creates_nested_directory() -> Result<()> {
    let dir = TestDir::new()?;
    let profile = dir.path().join("nested/profile");
    assert_eq!(browser::prepare_profile(&profile)?, profile);
    assert!(profile.is_dir());
    Ok(())
}

#[test]
fn prepare_profile_rejects_a_file() -> Result<()> {
    let dir = TestDir::new()?;
    let profile = dir.path().join("profile");
    std::fs::write(&profile, b"file")?;
    let error = browser::prepare_profile(&profile).expect_err("a file cannot be a profile");
    assert!(format!("{error:#}").contains("Failed to create Chrome profile directory"));
    Ok(())
}

#[test]
fn profile_lock_state_reports_an_unlocked_profile() -> Result<()> {
    let dir = TestDir::new()?;
    assert_eq!(
        browser::profile_lock_state(dir.path())?,
        ProfileLockState::Unlocked
    );
    assert_eq!(browser::prepare_profile(dir.path())?, dir.path());
    Ok(())
}

#[test]
fn profile_lock_state_reports_a_regular_file_lock_as_stale() -> Result<()> {
    let dir = TestDir::new()?;
    std::fs::write(dir.path().join("SingletonLock"), b"locked")?;
    let state = browser::profile_lock_state(dir.path())?;
    assert!(matches!(state, ProfileLockState::Stale { .. }), "{state:?}");
    Ok(())
}

#[test]
fn profile_lock_state_reports_an_unparsable_lock_target_as_stale() -> Result<()> {
    let dir = TestDir::new()?;
    write_lock_symlink(dir.path(), "host-notapid")?;
    let state = browser::profile_lock_state(dir.path())?;
    assert!(matches!(state, ProfileLockState::Stale { .. }), "{state:?}");
    Ok(())
}

#[test]
fn profile_lock_state_reports_a_lock_target_without_a_pid_as_stale() -> Result<()> {
    let dir = TestDir::new()?;
    write_lock_symlink(dir.path(), "myhost")?;
    let state = browser::profile_lock_state(dir.path())?;
    assert!(matches!(state, ProfileLockState::Stale { .. }), "{state:?}");
    Ok(())
}

#[test]
fn parse_lock_target_keeps_a_hyphen_in_the_hostname() {
    assert_eq!(
        browser::parse_lock_target("my-host-4242"),
        Some((4242, "my-host"))
    );
    assert_eq!(browser::parse_lock_target("host"), None);
    assert_eq!(browser::parse_lock_target("host-"), None);
    assert_eq!(browser::parse_lock_target("-4242"), Some((4242, "")));
}

#[test]
fn profile_lock_state_reports_a_dead_owner_as_stale() -> Result<()> {
    let dir = TestDir::new()?;
    let pid = dead_child_pid()?;
    write_lock_symlink(dir.path(), &format!("test-host-{pid}"))?;
    let state = browser::profile_lock_state(dir.path())?;
    let ProfileLockState::Stale { reason } = &state else {
        panic!("a dead owner must be stale, got {state:?}");
    };
    assert!(reason.contains(&pid.to_string()), "{reason}");
    Ok(())
}

#[test]
fn classify_lock_target_skips_the_probe_for_an_invalid_pid() {
    let state = classify_lock_target(Some("host-4294967295"), |_| {
        panic!("the probe must not run for an invalid PID")
    });
    assert!(matches!(state, ProfileLockState::Stale { .. }), "{state:?}");
}

#[test]
fn lock_owner_from_cmdline_rejects_a_foreign_process() -> Result<()> {
    let dir = TestDir::new()?;
    assert_eq!(
        lock_owner_from_cmdline(b"sleep\x0060\x00", dir.path()),
        LockOwnerProbe::OtherProcess
    );
    // A live PID that belongs to a foreign process is a stale lock.
    let pid = std::process::id();
    let state = classify_lock_target(Some(&format!("test-host-{pid}")), |probed| {
        assert_eq!(probed, pid);
        LockOwnerProbe::OtherProcess
    });
    assert!(matches!(state, ProfileLockState::Stale { .. }), "{state:?}");
    Ok(())
}

#[test]
fn lock_owner_from_cmdline_rejects_another_profile() -> Result<()> {
    let dir = TestDir::new()?;
    assert_eq!(
        lock_owner_from_cmdline(b"chromium\0--user-data-dir=/somewhere/else\0", dir.path()),
        LockOwnerProbe::OtherProcess
    );
    assert_eq!(
        lock_owner_from_cmdline(b"chromium\0--user-data-dir=\0", dir.path()),
        LockOwnerProbe::OtherProcess
    );
    Ok(())
}

#[test]
fn lock_owner_from_cmdline_accepts_the_profile() -> Result<()> {
    let dir = TestDir::new()?;
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile)?;
    let profile_text = profile.to_str().context("the test path is UTF-8")?;
    let cmdline = format!("chromium\0--headless\0--user-data-dir={profile_text}\0");
    assert_eq!(
        lock_owner_from_cmdline(cmdline.as_bytes(), &profile),
        LockOwnerProbe::Chromium
    );
    Ok(())
}

#[test]
fn lock_owner_from_cmdline_requires_a_chromium_binary() -> Result<()> {
    let dir = TestDir::new()?;
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile)?;
    let profile_text = profile.to_str().context("the test path is UTF-8")?;
    let cmdline = format!("sleep\0--user-data-dir={profile_text}\0");
    assert_eq!(
        lock_owner_from_cmdline(cmdline.as_bytes(), &profile),
        LockOwnerProbe::OtherProcess
    );
    Ok(())
}

#[test]
fn lock_owner_from_cmdline_rejects_invalid_utf8() -> Result<()> {
    let dir = TestDir::new()?;
    assert_eq!(
        lock_owner_from_cmdline(b"chromium\0--user-data-dir=\xff\0", dir.path()),
        LockOwnerProbe::Unknown
    );
    Ok(())
}

#[test]
fn classify_lock_target_reports_a_live_chromium() {
    let pid = std::process::id();
    let state = classify_lock_target(Some(&format!("test-host-{pid}")), |probed| {
        assert_eq!(probed, pid);
        LockOwnerProbe::Chromium
    });
    assert_eq!(state, ProfileLockState::Live { pid });
}

#[test]
fn classify_lock_target_reports_an_unknown_owner_as_live() {
    let state = classify_lock_target(Some("test-host-4242"), |_| LockOwnerProbe::Unknown);
    assert_eq!(state, ProfileLockState::Live { pid: 4242 });
}

#[test]
fn prepare_profile_removes_a_stale_lock() -> Result<()> {
    let dir = TestDir::new()?;
    let pid = dead_child_pid()?;
    write_lock_symlink(dir.path(), &format!("test-host-{pid}"))?;
    std::fs::write(dir.path().join("SingletonSocket"), b"socket")?;
    std::fs::write(dir.path().join("SingletonCookie"), b"cookie")?;

    assert_eq!(browser::prepare_profile(dir.path())?, dir.path());
    assert!(!dir.path().join("SingletonLock").exists());
    assert!(!dir.path().join("SingletonSocket").exists());
    assert!(!dir.path().join("SingletonCookie").exists());
    Ok(())
}

#[test]
fn prepare_profile_ignores_missing_singleton_entries() -> Result<()> {
    let dir = TestDir::new()?;
    let pid = dead_child_pid()?;
    write_lock_symlink(dir.path(), &format!("test-host-{pid}"))?;

    assert_eq!(browser::prepare_profile(dir.path())?, dir.path());
    assert!(!dir.path().join("SingletonLock").exists());
    Ok(())
}

#[test]
fn live_lock_error_names_the_owner() -> Result<()> {
    let dir = TestDir::new()?;
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile)?;
    let pid = std::process::id();
    let error = ProfileLockState::Live { pid }
        .ensure_available(&profile)
        .expect_err("a live lock blocks the launch");
    let message = format!("{error:#}");
    assert!(message.contains(&pid.to_string()), "{message}");
    assert!(
        message.contains(&profile.display().to_string()),
        "{message}"
    );
    assert!(
        ProfileLockState::Unlocked
            .ensure_available(&profile)
            .is_ok()
    );
    Ok(())
}

/// A graceful close lets Chromium remove the singleton files of its profile.
#[test]
#[ignore = "requires Chrome/Chromium installed on the host and a non-root user"]
fn graceful_shutdown_leaves_no_singleton_files() -> Result<()> {
    let dir = TestDir::new()?;
    let profile = dir.path().join("profile");

    let browser = browser::launch_browser(&profile)?;
    browser::close_browser_gracefully(&browser)?;
    drop(browser);

    for name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        assert!(
            !profile.join(name).exists(),
            "{name} must be removed by the Chromium shutdown"
        );
    }
    assert!(profile.is_dir(), "the profile directory must remain");
    Ok(())
}

/// Open multiple tabs in parallel and verify they all succeed.
/// Each thread navigates to a data URI with unique content, then reads it back
/// via JS to confirm the tab loaded correctly.
#[test]
#[ignore = "requires Chrome/Chromium installed on the host"]
fn parallel_open_tab() -> Result<()> {
    const NUM_TABS: usize = 4;

    let barrier = Arc::new(Barrier::new(NUM_TABS));
    let handles: Vec<_> = (0..NUM_TABS)
        .map(|i| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                // Synchronize so all threads call open_tab concurrently
                barrier.wait();

                let content = format!("page-{i}");
                let url = format!("data:text/html,<title>{content}</title><p>{content}</p>");
                let tab = browser::open_tab(&url).expect("open_tab failed");

                let result = tab
                    .evaluate("document.title", false)
                    .expect("JS eval failed");
                let title = result.value.as_ref().and_then(|v| v.as_str()).unwrap_or("");
                assert_eq!(title, content, "tab {i} has wrong title");
            })
        })
        .collect();

    for (i, h) in handles.into_iter().enumerate() {
        h.join()
            .unwrap_or_else(|e| panic!("thread {i} panicked: {e:?}"));
    }
    Ok(())
}

/// After all TabGuards are dropped, active_tabs should be 0.
#[test]
#[ignore = "requires Chrome/Chromium installed on the host"]
fn tab_guard_cleanup() -> Result<()> {
    {
        let tab = browser::open_tab("data:text/html,<p>cleanup-test</p>")?;
        let result = tab.evaluate("document.querySelector('p').textContent", false)?;
        assert_eq!(
            result.value.as_ref().and_then(|v| v.as_str()),
            Some("cleanup-test"),
        );
        // tab dropped here
    }

    // Open another tab to confirm the browser is still alive and reusable
    let tab2 = browser::open_tab("data:text/html,<p>still-alive</p>")?;
    let result = tab2.evaluate("document.querySelector('p').textContent", false)?;
    assert_eq!(
        result.value.as_ref().and_then(|v| v.as_str()),
        Some("still-alive"),
    );
    Ok(())
}
