use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, ensure};
use fs2::FileExt;
use llm_rs::tool::CancellationToken;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fstat, fstatat};

/// Record the modification time of a file before an approval flow.
/// Returns `None` if the file doesn't exist yet (new file).
pub fn record_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Write `content` to `path` with exclusive advisory lock and mtime verification.
///
/// `pre_mtime` is the mtime recorded before the approval flow (from `record_mtime`).
/// If the file was modified between the recording and the write, returns an error.
///
/// For new files (`pre_mtime` is `None`), verifies the file still doesn't exist
/// before writing.
///
/// Returns `true` if the file existed before this write, `false` if it was newly created.
pub fn locked_write(path: &Path, content: &[u8], pre_mtime: Option<SystemTime>) -> Result<bool> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| anyhow!("Failed to open {} for writing: {}", path.display(), e))?;

    file.lock_exclusive()
        .map_err(|e| anyhow!("Failed to lock {}: {}", path.display(), e))?;
    locked_write_file(file, path, content, pre_mtime, None)
}

pub(crate) async fn locked_write_no_follow(
    path: &Path,
    content: &[u8],
    pre_mtime: Option<SystemTime>,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(!cancel.is_cancelled(), "Write cancelled.");
    let parent = path.parent().context("Missing parent directory")?;
    let name = path.file_name().context("Missing file name")?;
    let flags = OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    // Anchor each component to its open parent. A link swap cannot redirect the next open.
    let dir_flags = flags | OFlag::O_DIRECTORY;
    #[cfg(target_os = "linux")]
    let dir_flags = dir_flags | OFlag::O_PATH;
    let open_parent = || -> Result<File> {
        let mut dir = File::open("/")?;
        for component in parent.strip_prefix("/")? {
            dir = openat(&dir, component, dir_flags, Mode::empty())?.into();
        }
        Ok(dir)
    };
    let mut flags = flags | OFlag::O_WRONLY | OFlag::O_NONBLOCK;
    if pre_mtime.is_none() {
        flags |= OFlag::O_CREAT | OFlag::O_EXCL;
    }
    let file = File::from(openat(
        &open_parent()?,
        name,
        flags,
        Mode::from_bits_truncate(0o666),
    )?);
    while let Err(error) = file.try_lock_exclusive() {
        if error.kind() != ErrorKind::WouldBlock {
            return Err(error).context("Failed to lock the file");
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(anyhow!("Write cancelled.")),
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
    let locked = fstat(&file)?;
    let target = fstatat(&open_parent()?, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    ensure!(
        (locked.st_dev, locked.st_ino) == (target.st_dev, target.st_ino),
        "The destination changed while waiting for the lock."
    );
    locked_write_file(file, path, content, pre_mtime, Some(cancel))?;
    Ok(())
}

fn locked_write_file(
    file: File,
    path: &Path,
    content: &[u8],
    pre_mtime: Option<SystemTime>,
    cancel: Option<&CancellationToken>,
) -> Result<bool> {
    // Check existence and mtime after acquiring the lock to avoid TOCTOU races.
    let metadata = file
        .metadata()
        .map_err(|e| anyhow!("Failed to read metadata for {}: {}", path.display(), e))?;
    let current_mtime = metadata.modified().ok();
    let existed = metadata.len() > 0 || pre_mtime.is_some();

    if pre_mtime.is_none() && current_mtime.is_some() && metadata.len() > 0 {
        return Err(anyhow!(
            "File {} was created while waiting for approval. Aborting write to prevent data loss.",
            path.display()
        ));
    }

    // Verify mtime hasn't changed since user saw the preview
    if pre_mtime.is_some() && pre_mtime != current_mtime {
        return Err(anyhow!(
            "File {} was modified while waiting for approval. Aborting write to prevent data loss.",
            path.display()
        ));
    }

    ensure!(
        !cancel.is_some_and(CancellationToken::is_cancelled),
        "Write cancelled."
    );
    file.set_len(0)
        .map_err(|e| anyhow!("Failed to truncate {}: {}", path.display(), e))?;
    (&file)
        .write_all(content)
        .map_err(|e| anyhow!("Failed to write {}: {}", path.display(), e))?;

    // Lock released on drop
    Ok(existed)
}
