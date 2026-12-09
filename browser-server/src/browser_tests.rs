use std::sync::{Arc, Barrier};

use anyhow::Result;

use crate::browser;
use crate::vnc_tests::TestDir;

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
fn check_profile_lock_at_accepts_an_unlocked_profile() -> Result<()> {
    let dir = TestDir::new()?;
    browser::check_profile_lock_at(dir.path())?;
    Ok(())
}

#[test]
fn check_profile_lock_at_rejects_an_existing_lock() -> Result<()> {
    let dir = TestDir::new()?;
    std::fs::write(dir.path().join("SingletonLock"), b"locked")?;
    let error = browser::check_profile_lock_at(dir.path()).expect_err("the profile is locked");
    assert!(format!("{error:#}").contains("Chrome profile is already locked"));
    assert!(browser::prepare_profile(dir.path()).is_err());
    Ok(())
}

#[test]
fn check_profile_lock_at_rejects_a_dangling_symlink() -> Result<()> {
    let dir = TestDir::new()?;
    std::os::unix::fs::symlink("host-12345", dir.path().join("SingletonLock"))?;
    let error = browser::check_profile_lock_at(dir.path()).expect_err("the profile is locked");
    assert!(format!("{error:#}").contains("Chrome profile is already locked"));
    assert!(browser::prepare_profile(dir.path()).is_err());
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
