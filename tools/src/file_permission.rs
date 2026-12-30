use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use llm_rs::permission::{SCOPE_FILE_READ, SCOPE_FILE_WRITE, ScopedPermissionManager};

/// Determine the directory to use for permission checks.
///
/// For directories, uses the path itself. For files, uses the parent directory.
fn permission_dir_for(canonical_path: &Path, is_dir: bool) -> PathBuf {
    if is_dir {
        canonical_path.to_path_buf()
    } else {
        canonical_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| canonical_path.to_path_buf())
    }
}

/// If `dir` is inside the project directory (cwd), return cwd so that a single
/// permission grant covers the whole project. Otherwise return `dir` unchanged.
fn widen_to_project_dir(dir: &Path) -> PathBuf {
    let cwd = match std::env::current_dir().and_then(|p| p.canonicalize()) {
        Ok(c) => c,
        Err(_) => return dir.to_path_buf(),
    };
    if dir.starts_with(&cwd) {
        cwd
    } else {
        dir.to_path_buf()
    }
}

/// Walk from `start_path` itself, then its ancestors up to root, checking for
/// a stored permission. Starting at the path itself means exact-file-path
/// grants (e.g. a default `/dev/null` grant) match, while directory grants
/// still cover everything below them.
fn has_ancestor_permission(
    permission: &ScopedPermissionManager,
    scope: &str,
    start_path: &Path,
) -> Result<bool> {
    let mut ancestor: Option<&Path> = Some(start_path);
    while let Some(dir) = ancestor {
        let dir_str = tcode_encoding::path_to_str(dir)?;
        if permission.has_permission_for(scope, "path", dir_str) {
            return Ok(true);
        }
        ancestor = dir.parent();
    }
    Ok(false)
}

/// Canonicalize a path, handling non-existent files by canonicalizing the parent
/// directory and appending the filename. Returns `(canonical_path, exists)`.
async fn canonicalize_path(path: &Path) -> Result<(PathBuf, bool)> {
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        let canonical = tokio::fs::canonicalize(path)
            .await
            .map_err(|e| anyhow!("Failed to resolve path {}: {}", path.display(), e))?;
        Ok((canonical, true))
    } else {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("No parent directory for {}", path.display()))?;
        let filename = path
            .file_name()
            .ok_or_else(|| anyhow!("No filename in path {}", path.display()))?;
        let canonical_parent = tokio::fs::canonicalize(parent).await.map_err(|e| {
            anyhow!(
                "Failed to resolve parent directory {}: {}",
                parent.display(),
                e
            )
        })?;
        Ok((canonical_parent.join(filename), false))
    }
}

/// Check whether the caller has permission to read `path`.
///
/// Checks for a stored `file_read` permission (hierarchical: the canonical
/// path itself, then its ancestor directories) or prompts the user. The
/// initial cwd read permission is granted at session start and appears in
/// the permission tree so it can be revoked.
pub async fn check_file_read_permission(
    permission: &ScopedPermissionManager,
    path: &Path,
    is_dir: bool,
) -> Result<()> {
    let (canonical_path, exists) = canonicalize_path(path).await?;
    if !exists {
        return Err(anyhow!("Path does not exist: {}", path.display()));
    }

    let permission_dir = permission_dir_for(&canonical_path, is_dir);
    if has_ancestor_permission(permission, SCOPE_FILE_READ, &canonical_path)? {
        return Ok(());
    }

    let permission_dir_str = tcode_encoding::path_to_str(&permission_dir)?.to_string();
    // NOTE: `permission_dir_str` must be a real canonicalized path, never the
    // literal "*". "*" is reserved as a wildcard in the permission store and
    // only enters storage via the user-initiated add-permission UI flow.
    permission
        .ask_permission_for(
            SCOPE_FILE_READ,
            &format!("Allow read access to {}?", path.display()),
            "path",
            &permission_dir_str,
        )
        .await
}

/// Check whether the caller has permission to write `path`.
///
/// Writes always require explicit permission — even for paths inside cwd.
/// Prompts with a preview so the user can inspect the change. The caller
/// controls what is shown via `preview_content` and `preview_type` (e.g. a
/// file extension like `"rs"` for full-content previews, or `"tcodediff"`
/// for diff previews).
///
/// When the file is inside the project directory (cwd), the permission prompt
/// covers the entire project folder instead of just the parent directory,
/// so a single "allow for session/project" grants write access project-wide.
///
/// The permission check walks the canonical path itself and then its
/// ancestors, so exact-file-path grants (e.g. the default `/dev/null` grant)
/// match, and a stored grant on any directory along the path — not just the
/// prompt's project root — approves writes beneath it. The walk only matches
/// existing explicit grants; it never grants anything by itself.
pub async fn check_file_write_permission(
    permission: &ScopedPermissionManager,
    path: &Path,
    preview_content: &str,
    preview_type: &str,
) -> Result<()> {
    let (canonical_path, exists) = canonicalize_path(path).await?;
    let prompt = if exists {
        format!("Allow write to existing file {}?", path.display())
    } else {
        format!("Allow creating new file {}?", path.display())
    };
    check_resolved_write_permission(
        permission,
        &canonical_path,
        &prompt,
        preview_content,
        preview_type,
    )
    .await
}

pub(crate) async fn check_resolved_write_permission(
    permission: &ScopedPermissionManager,
    canonical_path: &Path,
    prompt: &str,
    preview_content: &str,
    preview_type: &str,
) -> Result<()> {
    if has_ancestor_permission(permission, SCOPE_FILE_WRITE, canonical_path)? {
        return Ok(());
    }
    let parent_dir = permission_dir_for(canonical_path, false);
    let permission_dir = widen_to_project_dir(&parent_dir);
    let permission_dir_str = tcode_encoding::path_to_str(&permission_dir)?;

    permission
        // NOTE: `permission_dir_str` must be a real canonicalized path, never
        // the literal "*". "*" is reserved as a wildcard in the permission
        // store and only enters storage via the add-permission UI.
        .ask_permission_with_preview(
            SCOPE_FILE_WRITE,
            prompt,
            "path",
            permission_dir_str,
            preview_content,
            preview_type,
        )
        .await
}
