mod approve_ui;
mod branch;
mod claude_auth;
mod cli_runtime;
mod config_wizard;
mod container;
mod dash;
mod display;
mod edit;
mod hscroll;
mod openai_auth;
mod permission_ui;
mod session_picker;
mod subagent_tree;
mod tool_call_display;
mod tree;
mod tree_nav;
mod tty_stdio;

mod project_config;

pub(crate) use tcode_runtime::bootstrap::{auth_command_for_profile, create_llm};
pub(crate) use tcode_runtime::{config, protocol, server, session};

#[cfg(test)]
mod branch_tests;

#[cfg(test)]
mod project_config_tests;

#[cfg(test)]
mod cli_runtime_tests;

#[cfg(test)]
mod config_tests;

#[cfg(test)]
mod config_wizard_tests;

#[cfg(test)]
mod oauth_profile_tests;

#[cfg(test)]
mod subagent_tree_tests;

#[cfg(test)]
mod dash_tests;

#[cfg(test)]
mod hscroll_tests;

#[cfg(test)]
mod permission_ui_tests;

#[cfg(test)]
mod lua_tests;

#[cfg(test)]
mod attach_warning_tests;

#[cfg(test)]
mod module_cache_tests;

#[cfg(test)]
mod tracing_setup_tests;

#[cfg(test)]
mod session_label_tests;

#[cfg(test)]
mod test_support;

use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use tcode_encoding::{non_utf8_output_message, path_to_str};
use tokio::process::Child;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

/// Escape a string for use inside a Lua single-quoted string literal.
/// Replaces `\` with `\\`, `'` with `\'`, newlines/carriage returns with
/// their escape sequences, and every other C0 control byte plus DEL with a
/// zero-padded 3-digit decimal escape (`\007`, `\013`). Lua source cannot
/// contain raw control bytes such as NUL, and a fixed 3-digit escape stays
/// unambiguous when followed by a digit.
pub(crate) fn lua_escape(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                write!(out, "\\{:03}", c as u32).expect("writing to String cannot fail");
            }
            c => out.push(c),
        }
    }
    out
}

/// Gracefully stop a neovim child: SIGTERM with timeout, then SIGKILL.
pub(crate) async fn terminate_child(child: &mut Child) -> Result<()> {
    let graceful = child.id().is_some_and(|pid| {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .is_ok()
    });
    if !graceful
        || tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
    {
        child.kill().await.context("Failed to kill neovim")?;
    }
    Ok(())
}

use display::DisplayClient;
use edit::EditClient;
use llm_rs::llm::{ChatOptions, LLM};
use server::Server;
use session::Session;
use tcode_runtime::bootstrap::{
    RuntimeProbeStatus, browser_server_socket_path, build_chat_options, init_browser_client,
    parse_search_engine, probe_runtime_status,
};
use tcode_runtime::protocol::{RuntimeOwnerKind, SessionRuntimeInfo};
use tcode_runtime::session::{
    SessionMeta, SessionMode, ensure_session_mode_initialized, read_session_meta,
    read_session_mode, validate_session_path,
};
use tool_call_display::ToolCallDisplayClient;

#[derive(Parser)]
#[command(name = "tcode")]
#[command(version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_HASH"), ")"))]
#[command(about = "Terminal-based LLM conversation interface with neovim")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Session ID (defaults to tmux session name or "default")
    #[arg(long)]
    session: Option<String>,

    /// Config profile to use (loads ~/.tcode/config-<profile>.toml)
    #[arg(short = 'p', long)]
    profile: Option<String>,

    /// Name or ID of a running container to exec bash commands into
    #[arg(short = 'c', long = "container")]
    container: Option<String>,

    /// Container runtime CLI to use (default: docker)
    #[arg(long = "container-runtime", default_value = "docker", value_parser = ["docker", "podman"], requires = "container")]
    container_runtime: String,

    /// Force no container, even if the project config specifies one
    #[arg(long = "no-container", conflicts_with = "container")]
    no_container: bool,
}

/// Accept a non-empty session name. An empty name is a removal, which is sent
/// as `--clear` instead.
fn non_empty_session_name(value: &str) -> std::result::Result<String, String> {
    if value.is_empty() {
        Err("a name must not be empty; use --clear to remove the name".to_string())
    } else {
        Ok(value.to_string())
    }
}

/// Accept a session token usage limit percentage from 1 to 100.
fn token_limit_percent(value: &str) -> std::result::Result<u8, String> {
    const ERROR: &str = "token limit must be an integer from 1 to 100";
    let percent = value.parse::<u8>().map_err(|_| ERROR.to_string())?;
    if (1..=100).contains(&percent) {
        Ok(percent)
    } else {
        Err(ERROR.to_string())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VncSize {
    width: u32,
    height: u32,
}

impl FromStr for VncSize {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        const ERROR: &str = "VNC size must be WIDTHxHEIGHT, with each dimension between 1 and 8192";
        let (width, height) = value.split_once('x').ok_or_else(|| ERROR.to_string())?;
        let width = width.parse::<u32>().map_err(|_| ERROR.to_string())?;
        let height = height.parse::<u32>().map_err(|_| ERROR.to_string())?;
        if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
            return Err(ERROR.to_string());
        }
        Ok(Self { width, height })
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Start the server only (for standalone mode)
    Serve,
    /// Open edit window to compose messages
    Edit {
        /// Target a specific subagent conversation (for interactive recovery)
        #[arg(long)]
        conversation_id: Option<String>,
    },
    /// Open display window to view conversation
    Display {
        /// Whether this is a subagent display (skips exit confirmation)
        #[arg(long, default_value_t = false)]
        is_subagent: bool,
    },
    /// Show details of a specific tool call
    ToolCall {
        /// The tool call ID to display
        tool_call_id: String,
    },
    /// Launch Chrome browser with persistent profile for login setup
    Browser {
        /// Serve the browser through a VNC web UI
        #[arg(long)]
        vnc: bool,

        /// TCP port for the VNC web UI
        #[arg(long, value_name = "PORT", default_value_t = 6080, value_parser = clap::value_parser!(u16).range(1..), requires = "vnc")]
        vnc_port: u16,

        /// IPv4 address for the VNC web UI
        #[arg(long, value_name = "IPV4", default_value_t = Ipv4Addr::LOCALHOST, requires = "vnc")]
        vnc_bind_host: Ipv4Addr,

        /// Screen and browser window size, WIDTHxHEIGHT (1-8192 per dimension)
        #[arg(long, value_name = "WxH", default_value = "1440x900", requires = "vnc")]
        vnc_size: VncSize,
    },
    /// Authenticate with Claude via OAuth and get an API key
    ClaudeAuth,
    /// Authenticate with OpenAI via OAuth (Codex subscription)
    OpenaiAuth,
    /// Interactively create a new config file
    Config,
    /// Add a web user for tcode remote multi-user access
    AddWebUser {
        /// Username for the new web user
        username: String,
        /// Overwrite existing user if present
        #[arg(long)]
        force: bool,
    },
    /// Attach to an existing session and resume the conversation
    ///
    /// Must be run inside tmux. With `--session`, attaches directly; otherwise
    /// an interactive picker is shown. The picker opens in "current folder"
    /// mode, listing sessions whose recorded working directory matches the
    /// current folder; press Tab to toggle to all sessions. Attaching from a
    /// folder different from the session's recorded working directory prints a
    /// warning and requires explicit confirmation before attaching.
    Attach,
    /// Branch off a new independent session at a user message (clone history up to, not including, that message)
    ///
    /// Must be run from the source session's working directory; otherwise the
    /// command is rejected.
    Branch {
        /// The display msg_id of the target user message
        msg_id: i64,
    },
    /// Cancel a running tool call
    CancelTool {
        /// The tool call ID to cancel
        tool_call_id: String,
    },
    /// Cancel an entire conversation (cascades to all tools and child subagents)
    CancelConversation {
        /// The conversation ID to cancel
        conversation_id: String,
    },
    /// Set or clear the session name (used by the `gn` keybinding)
    SetName {
        /// New name. Required unless --clear is given.
        #[arg(
            value_parser = non_empty_session_name,
            conflicts_with = "clear",
            required_unless_present = "clear"
        )]
        name: Option<String>,
        /// Remove the name
        #[arg(long)]
        clear: bool,
    },
    /// Set or clear the session token usage limit (claude-oauth and open-ai-oauth sessions only)
    SetTokenLimit {
        /// Limit percentage, 1-100. Required unless --clear is given.
        #[arg(
            value_parser = token_limit_percent,
            conflicts_with = "clear",
            required_unless_present = "clear"
        )]
        percent: Option<u8>,
        /// Remove the limit
        #[arg(long)]
        clear: bool,
    },
    /// List active sessions
    Sessions,
    /// Show tree view of subagents and tool calls
    Tree,
    /// Show a live dashboard of CLI sessions
    Dash,
    /// Open a tool-call detail view in a new tmux window
    OpenToolCall {
        /// The tool call ID to display
        tool_call_id: String,
    },
    /// Open a subagent display+edit split in a new tmux window
    OpenSubagent {
        /// The conversation ID of the subagent
        conversation_id: String,
    },
    /// Show the permission tree view
    Permission,
    /// Open pending tool approvals one by one (used by Ctrl-P shortcut)
    ApproveNext,
    /// Approve or manage a permission (used in tmux display-popup)
    Approve {
        /// Tool name
        #[arg(long)]
        tool: String,
        /// Permission key
        #[arg(long)]
        key: String,
        /// Permission value
        #[arg(long, required_unless_present = "add")]
        value: Option<String>,
        /// Manage (revoke) mode instead of approve mode
        #[arg(long)]
        manage: bool,
        /// Add-permission mode (interactive value input)
        #[arg(long, conflicts_with = "manage")]
        add: bool,
        /// Human-readable prompt describing what is being approved
        #[arg(long, default_value = "")]
        prompt: String,
        /// Per-invocation request ID (UUID) for AllowOnce targeting
        #[arg(long)]
        request_id: Option<String>,
        /// Path to a preview file (for "[v] View in nvim" support)
        #[arg(long)]
        preview_file_path: Option<String>,
        /// Only offer "Allow once" and "Deny" (no session/project caching)
        #[arg(long)]
        once_only: bool,
    },
    /// Print the path to the project config directory (~/.tcode/projects/<hash>/)
    ProjectConfigPath,
    /// Start the web backend for browser access.
    ///
    /// Binds to 127.0.0.1 by default. Pass `--host 0.0.0.0` (or another
    /// interface address) to listen for connections from other machines.
    ///
    /// `-p <profile>` is accepted at the top level and loads the matching
    /// config/auth data for sessions created through the web UI.
    ///
    /// Prefer `TCODE_REMOTE_PASSWORD=<secret>` over `--password` to avoid
    /// leaking the secret into `ps` / shell history. The password is stored
    /// as-received (no trimming), so leading/trailing whitespace in the
    /// secret is significant at login time.
    Remote {
        /// TCP port to bind. Required — no default, so the operator always
        /// chooses a port and avoids silent collisions. `--port 0` is rejected
        /// at parse time; pick a concrete port.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,

        /// IP address to bind. Defaults to 127.0.0.1 for safe local-only access.
        /// Use 0.0.0.0 or :: to listen on all IPv4 or IPv6 interfaces.
        #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
        host: IpAddr,

        /// Allow browser auth over direct plain HTTP by omitting the Secure
        /// attribute from auth cookies. This exposes the login password and
        /// session cookie to anyone who can observe the network path.
        #[arg(long)]
        allow_insecure_http: bool,
    },
}

/// Embedded Lua source, compiled into the binary.
const TCODE_LUA: &str = include_str!("../lua/tcode.lua");

/// Embedded tree-sitter query files for the tcode filetype.
const INJECTIONS_SCM: &str = include_str!("../../tree-sitter-tcode/queries/injections.scm");
const HIGHLIGHTS_SCM: &str = include_str!("../../tree-sitter-tcode/queries/highlights.scm");

/// Format marker for the cache entry layout. Both hashes below prefix their
/// inputs with this, so a change to the entry structure (new or renamed
/// files) yields a fresh cache key instead of silently reusing a stale
/// entry; bump it whenever the entry layout changes.
const CACHE_ENTRY_FORMAT: &[u8] = b"tcode-cache-entry-v1";

/// SHA-256 (lowercase hex) over the layout marker and the concatenated
/// embedded content `TCODE_LUA || INJECTIONS_SCM || HIGHLIGHTS_SCM`. The
/// plain cache entry dir is named by this hash, so a present entry is
/// authoritative and never needs verification.
fn content_hash() -> String {
    let bytes = [
        CACHE_ENTRY_FORMAT,
        TCODE_LUA.as_bytes(),
        INJECTIONS_SCM.as_bytes(),
        HIGHLIGHTS_SCM.as_bytes(),
    ]
    .concat();
    sha256_hex(&bytes)
}

/// SHA-256 (lowercase hex) over the layout marker and the exact module bytes
/// written to a skills entry (`skills tables || TCODE_LUA`), so the skills
/// entry dir name matches its content.
fn skills_hash(module_content: &str) -> String {
    let bytes = [CACHE_ENTRY_FORMAT, module_content.as_bytes()].concat();
    sha256_hex(&bytes)
}

/// Lowercase hex encoding of the SHA-256 digest of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(out, "{byte:02x}").expect("writing to String cannot fail");
    }
    out
}

/// Build the module source for the skills variant: `_G.tcode_skills` and
/// `_G.tcode_skill_descriptions` preamble tables followed by the embedded
/// `TCODE_LUA` source. Skill bodies that fail to load are skipped with a
/// warning, and the descriptions table stays in sync with the names whose
/// bodies loaded successfully.
fn build_skills_module(user_skills: &[llm_rs::skill::SkillMeta]) -> String {
    use std::fmt::Write as _;
    let mut module = String::new();

    module.push_str("_G.tcode_skills = {\n");
    let mut loaded_names: Vec<&str> = Vec::new();
    for skill in user_skills {
        match llm_rs::skill::load_skill_body(skill) {
            Ok(body) => {
                writeln!(
                    module,
                    "  ['{}'] = '{}',",
                    lua_escape(&skill.name),
                    lua_escape(&body)
                )
                .expect("writing to String cannot fail");
                loaded_names.push(&skill.name);
            }
            Err(e) => {
                tracing::warn!("Failed to load skill body for '{}': {e}", skill.name);
            }
        }
    }
    module.push_str("}\n\n");

    module.push_str("_G.tcode_skill_descriptions = {\n");
    for skill in user_skills {
        if !loaded_names.contains(&skill.name.as_str()) {
            continue;
        }
        let desc = skill.description.as_deref().unwrap_or("");
        writeln!(
            module,
            "  ['{}'] = '{}',",
            lua_escape(&skill.name),
            lua_escape(desc)
        )
        .expect("writing to String cannot fail");
    }
    module.push_str("}\n\n");

    module.push_str(TCODE_LUA);
    module
}

/// Ensure the plain module cache entry `<cache_base>/<content_hash>/` exists
/// with `tcode.lua`, `queries/tcode/injections.scm`, and
/// `queries/tcode/highlights.scm`, and return the entry dir. The entry is
/// published atomically as a whole directory, so concurrent opens never see
/// a partial entry. If the entry dir already exists, nothing is written: the
/// dir name is the content hash, so a present entry is authoritative and
/// complete by construction.
fn ensure_module_cache(cache_base: &Path, content_hash: &str) -> Result<PathBuf> {
    let entry_dir = cache_base.join(content_hash);
    if entry_dir.is_dir() {
        return Ok(entry_dir);
    }
    publish_cache_entry(cache_base, content_hash, |tmp_dir| {
        fs::create_dir_all(tmp_dir)
            .with_context(|| format!("Failed to create cache temp dir {:?}", tmp_dir))?;
        let queries_dir = tmp_dir.join("queries").join("tcode");
        fs::create_dir_all(&queries_dir)
            .with_context(|| format!("Failed to create cache queries dir {:?}", queries_dir))?;
        fs::write(tmp_dir.join("tcode.lua"), TCODE_LUA)
            .with_context(|| format!("Failed to write tcode.lua in {:?}", tmp_dir))?;
        fs::write(queries_dir.join("injections.scm"), INJECTIONS_SCM)
            .with_context(|| format!("Failed to write injections.scm in {:?}", queries_dir))?;
        fs::write(queries_dir.join("highlights.scm"), HIGHLIGHTS_SCM)
            .with_context(|| format!("Failed to write highlights.scm in {:?}", queries_dir))?;
        Ok(())
    })
}

/// Ensure the skills cache entry `<cache_base>/<full_hash>/` exists with
/// `tcode.lua` containing `module_content`, and return the entry dir. Same
/// skip-if-exists and atomic-publish behavior as [`ensure_module_cache`]; the
/// skills entry needs no query files.
fn ensure_skills_module_cache(
    cache_base: &Path,
    full_hash: &str,
    module_content: &str,
) -> Result<PathBuf> {
    let entry_dir = cache_base.join(full_hash);
    if entry_dir.is_dir() {
        return Ok(entry_dir);
    }
    publish_cache_entry(cache_base, full_hash, |tmp_dir| {
        fs::create_dir_all(tmp_dir)
            .with_context(|| format!("Failed to create cache temp dir {:?}", tmp_dir))?;
        fs::write(tmp_dir.join("tcode.lua"), module_content)
            .with_context(|| format!("Failed to write tcode.lua in {:?}", tmp_dir))?;
        Ok(())
    })
}

/// Serializes cache publishes within this process so concurrent tasks can
/// never collide on the same pid-suffixed temp dir.
static CACHE_PUBLISH_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Publish a cache entry `<cache_base>/<name>` atomically: build its contents
/// in a temp dir `<cache_base>/.<name>.tmp.<pid>` via `build`, then rename
/// the whole directory into place. A directory rename publishes the entry
/// fully-formed or not at all, so concurrent opens never observe a partial
/// entry — this also covers a process killed between per-file writes. The
/// temp dir lives inside `cache_base` so the rename stays on one filesystem;
/// the `.<name>.tmp.<pid>` name is unique across processes, and publishes
/// within a process are serialized by [`CACHE_PUBLISH_LOCK`] with a re-check
/// of the entry under the lock. If the rename races another process that
/// published the same entry first (Linux returns ENOTEMPTY for a non-empty
/// target), this removes its own temp dir and returns the existing entry. On
/// any failure the temp dir is removed before the error is returned.
fn publish_cache_entry(
    cache_base: &Path,
    name: &str,
    build: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let entry_dir = cache_base.join(name);
    // Serialize publishes within this process: without this, two concurrent
    // tasks could share the same pid-suffixed temp dir and corrupt each
    // other's in-flight build.
    let _guard = CACHE_PUBLISH_LOCK.lock();
    // Re-check under the lock: a concurrent publisher in this process may
    // have created the entry between the caller's fast-path check and here.
    if entry_dir.is_dir() {
        return Ok(entry_dir);
    }
    let tmp_dir = cache_base.join(format!(".{name}.tmp.{}", std::process::id()));
    // Remove a stale temp dir left by a killed attempt at this exact path.
    if let Err(e) = fs::remove_dir_all(&tmp_dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("Failed to remove stale cache temp dir {:?}: {e}", tmp_dir);
    }
    if let Err(e) = build(&tmp_dir) {
        if let Err(cleanup) = fs::remove_dir_all(&tmp_dir) {
            tracing::warn!("Failed to clean up cache temp dir {:?}: {cleanup}", tmp_dir);
        }
        return Err(e);
    }
    match fs::rename(&tmp_dir, &entry_dir) {
        Ok(()) => Ok(entry_dir),
        Err(e) => {
            // Another process may have published the same entry first (Linux
            // returns ENOTEMPTY for a non-empty target dir). Whatever the
            // cause, drop our temp dir; a present entry wins.
            if entry_dir.is_dir() {
                tracing::warn!(
                    "Cache entry {:?} already exists after rename failure ({e}); discarding temp dir {:?}",
                    entry_dir,
                    tmp_dir
                );
            }
            if let Err(cleanup) = fs::remove_dir_all(&tmp_dir) {
                tracing::warn!("Failed to clean up cache temp dir {:?}: {cleanup}", tmp_dir);
            }
            if entry_dir.is_dir() {
                Ok(entry_dir)
            } else {
                Err(e).with_context(|| {
                    format!(
                        "Failed to publish cache entry {:?} from {:?}",
                        entry_dir, tmp_dir
                    )
                })
            }
        }
    }
}

fn is_in_tmux() -> bool {
    std::env::var("TMUX").is_ok()
}

/// Extract root session ID by stripping any /subagent-* suffix.
fn root_session_id(session_id: &str) -> String {
    session_id
        .split("/subagent-")
        .next()
        .unwrap_or(session_id)
        .to_string()
}

/// Reject a session ID that names a subagent conversation. The token usage
/// limit belongs to the root session that owns the account usage.
fn ensure_token_limit_session(session_id: &str) -> Result<()> {
    if root_session_id(session_id) != session_id {
        bail!("only root sessions can set a token limit");
    }
    Ok(())
}

/// Resolve session ID from CLI option, falling back to interactive picker.
/// Returns None if the user cancels the picker.
fn session_id_or_pick(opt: Option<String>) -> Result<Option<String>> {
    match opt {
        Some(id) => Ok(Some(id)),
        None => session_picker::pick_session(),
    }
}

/// Classify whether attaching from `current_dir` to a session recorded at
/// `recorded_cwd` is a cross-folder attach. Uses the picker's exact-match
/// semantics ([`session_picker::canonical_paths_match`]): both paths are
/// canonicalized and must be exactly equal.
///
/// Returns `Ok(true)` when the recorded cwd resolves to the current folder
/// (attach proceeds silently), `Ok(false)` when it resolves to a different
/// folder (warn and ask for explicit confirmation), and `Err(reason)` when
/// the check cannot be performed — no recorded cwd, a recorded cwd whose
/// folder no longer exists, or a current dir that cannot be resolved. The
/// error message is the human-readable reason.
fn cross_folder_check(recorded_cwd: Option<&str>, current_dir: &Path) -> Result<bool> {
    let Some(recorded_cwd) = recorded_cwd else {
        return Err(anyhow!("no recorded cwd"));
    };
    let recorded_cwd = std::fs::canonicalize(recorded_cwd)
        .map_err(|_| anyhow!("the recorded working directory no longer exists"))?;
    let current_dir = std::fs::canonicalize(current_dir)
        .map_err(|_| anyhow!("cannot resolve the current directory"))?;
    Ok(session_picker::canonical_paths_match(
        &recorded_cwd,
        &current_dir,
    ))
}

/// Format the warning shown when the cross-folder check cannot be performed
/// (no recorded cwd, deleted recorded folder, unresolvable current dir).
/// Ends with the `[y/N]` confirmation prompt (the default answer is No).
fn cross_folder_unverifiable_text(session_id: &str, reason: &str) -> String {
    format!(
        "\nCannot verify session {session_id}'s working directory ({reason}).\n\
It may have been started in another folder: the model's context and project\n\
settings (permissions.json, config.toml) are pinned to wherever it first ran,\n\
which may differ from your current folder.\n\nForce attach anyway? [y/N] "
    )
}

/// Format the cross-folder attach warning shown when the session's recorded
/// cwd differs from the current folder. Ends with the `[y/N]` confirmation
/// prompt (the default answer is No).
fn cross_folder_warning_text(session_id: &str, original_cwd: &str, current_cwd: &str) -> String {
    format!(
        "\nSession {session_id} was started in:\n  {original_cwd}\nbut you are now in:\n  {current_cwd}\n\n\
Attaching from a different folder can cause problems:\n\
- The model's context pins the current directory to {original_cwd} (and loads its\n  project instructions, e.g. `CLAUDE.md` or `AGENTS.md`); file paths and past tool\n  results in this conversation refer to that folder and may not exist here.\n\
- Project-scoped settings are keyed by folder: saved permissions (permissions.json)\n  and project container config (config.toml) will be loaded for the current folder,\n  not the session's original one. Previously approved operations may prompt again,\n  or project container behavior may silently change.\n\
- If the session runtime is not running, a new one starts in the current folder,\n  applying all of the above immediately.\n\n\
Note: this attach will not overwrite the session's recorded working directory;\n\
it stays pinned to the folder shown above.\n\nForce attach anyway? [y/N] "
    )
}

/// Read the user's answer to the force-attach prompt from stdin. Only `y` /
/// `yes` (trimmed, case-insensitive) confirms; empty input, anything else,
/// or EOF is treated as No.
fn confirm_force_attach() -> bool {
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        Err(e) => {
            tracing::warn!("failed to read attach confirmation from stdin: {e}");
            false
        }
    }
}

/// Validate the attach target without creating anything (no `Session::new`,
/// which would create the session directory): the id must be valid and the
/// session must have conversation state to resume. Bails with the same
/// "No conversation state found" error the attach flow always surfaced.
fn validate_attach_target(session_id: &str) -> Result<()> {
    validate_session_path(session_id)?;
    let session_dir = session::base_path()?.join(session_id);
    if !session_dir.join("conversation-state.json").exists() {
        anyhow::bail!(
            "No conversation state found for session '{}'. Nothing to resume.",
            session_id
        );
    }
    Ok(())
}

/// Read the session's meta without creating anything: reads
/// `session-meta.json` directly from `~/.tcode/sessions/<id>` (never
/// `Session::new`, which would create the directory). Returns `Ok(None)` when
/// the meta records nothing or cannot be read (logged; the attach then treats
/// the session as having no recorded cwd).
fn read_session_meta_non_creating(session_id: &str) -> Result<Option<SessionMeta>> {
    validate_session_path(session_id)?;
    let session_dir = session::base_path()?.join(session_id);
    match read_session_meta(&session_dir) {
        Ok(meta) => Ok(meta),
        Err(e) => {
            tracing::warn!("failed to read session meta for '{session_id}': {e}");
            Ok(None)
        }
    }
}

/// Ensure-on-open index repair for the attach path: registers the session
/// under the project of its recorded cwd so the current-folder picker view
/// can find it. Runs unconditionally after id resolution and before the
/// cross-folder warning check, so a declined force-attach still repairs the
/// index (it mirrors meta; independent of the prompt outcome). No-op when no
/// cwd is recorded or the id is a non-root (subagent) session name: only
/// root sessions are ever indexed, so those names are skipped silently.
/// Warn-only: a repair failure must never block the attach.
fn repair_session_index(session_id: &str, recorded_cwd: Option<&str>) {
    let Some(cwd) = recorded_cwd else {
        return;
    };
    if !session::is_root_session_name(session_id) {
        return;
    }
    if let Err(e) = tcode_runtime::project::ensure_session_indexed(session_id, Path::new(cwd)) {
        tracing::warn!(
            session_id,
            cwd,
            error = %e,
            "failed to repair session index during attach"
        );
    }
}

/// Cross-folder attach guard: when the session's recorded cwd differs from
/// the current folder, print an explanatory warning and require explicit
/// confirmation. Returns `Ok(true)` to proceed with the attach and `Ok(false)`
/// when the user declined (the caller should abort cleanly). When the check
/// cannot be performed (no recorded cwd, deleted recorded folder, unresolvable
/// current dir) the user is asked to confirm the unverifiable force-attach
/// instead of passing silently. Web-only sessions never prompt: their cwd is
/// deliberately not recorded, so there is nothing to verify against.
/// Applies regardless of whether the session runtime is currently active. The
/// recorded cwd comes from the attach path's single meta read (see
/// [`read_session_meta_non_creating`]).
fn confirm_cross_folder_attach(
    session_id: &str,
    recorded_cwd: Option<String>,
    session_mode: Option<SessionMode>,
) -> Result<bool> {
    if session_mode.is_some_and(SessionMode::is_web_only) {
        return Ok(true);
    }
    let current_dir = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!("failed to get current directory: {e}");
            return prompt_cross_folder_attach(&cross_folder_unverifiable_text(
                session_id,
                "cannot resolve the current directory",
            ));
        }
    };
    match cross_folder_check(recorded_cwd.as_deref(), &current_dir) {
        Ok(true) => Ok(true),
        Ok(false) => {
            let Some(original_cwd) = recorded_cwd else {
                // cross_folder_check only reports a mismatch when a recorded
                // cwd exists; treat this unreachable state as "proceed silently".
                tracing::warn!(
                    "cross-folder mismatch reported without a recorded cwd for '{session_id}'"
                );
                return Ok(true);
            };
            let current_cwd = match path_to_str(&current_dir) {
                Ok(cwd) => cwd.to_string(),
                Err(e) => {
                    // A non-UTF-8 current dir must never silently bypass the
                    // cross-folder confirmation: render it with Rust's lossless
                    // Debug escaping (same fallback as the picker) and prompt
                    // anyway.
                    tracing::warn!("current directory is not valid UTF-8: {e}");
                    format!("{current_dir:?}")
                }
            };
            prompt_cross_folder_attach(&cross_folder_warning_text(
                session_id,
                &original_cwd,
                &current_cwd,
            ))
        }
        Err(e) => {
            let reason = format!("{e}");
            tracing::warn!("cannot verify session '{session_id}' working directory: {reason}");
            prompt_cross_folder_attach(&cross_folder_unverifiable_text(session_id, &reason))
        }
    }
}

/// Print a force-attach warning and read the user's answer. Returns `Ok(true)`
/// to proceed with the attach and `Ok(false)` when the user declined (the
/// caller should abort cleanly).
fn prompt_cross_folder_attach(text: &str) -> Result<bool> {
    print!("{text}");
    std::io::stdout()
        .flush()
        .context("Failed to flush attach warning")?;
    if confirm_force_attach() {
        Ok(true)
    } else {
        println!("Aborted.");
        Ok(false)
    }
}

/// Send a message to the server and print the response.
async fn send_server_message(
    session: &Session,
    msg: protocol::ClientMessage,
    success_msg: &str,
) -> Result<()> {
    let response = tcode_runtime::bootstrap::send_socket_message(session.socket_path(), &msg)
        .await
        .context("Failed to connect to server socket. Is the server running?")?;
    if let Some(resp) = response {
        match resp {
            protocol::ServerMessage::Ack => println!("{}", success_msg),
            protocol::ServerMessage::Error { message } => eprintln!("Error: {}", message),
            _ => {}
        }
    }
    Ok(())
}

/// Send a message to the server and fail when the server does not acknowledge
/// it. An `Error` reply becomes an error that carries the server message, so
/// the process exits with a non-zero code.
async fn send_server_message_strict(session: &Session, msg: protocol::ClientMessage) -> Result<()> {
    let response = tcode_runtime::bootstrap::send_socket_message(session.socket_path(), &msg)
        .await
        .context("Failed to connect to server socket. Is the server running?")?;
    match response {
        Some(protocol::ServerMessage::Ack) => Ok(()),
        Some(protocol::ServerMessage::Error { message }) => bail!("{message}"),
        Some(other) => bail!("unexpected server reply: {:?}", other),
        None => bail!("the server closed the connection without a reply"),
    }
}

/// Run a tmux command via argv (no shell involved). Returns the stderr text
/// when tmux exits with a non-zero status, `Ok(None)` on success.
fn tmux_command_stderr(args: &[&str]) -> Result<Option<String>> {
    let output = Command::new("tmux")
        .args(args)
        .output()
        .context("failed to run tmux")?;
    if output.status.success() {
        return Ok(None);
    }
    let stderr = match std::str::from_utf8(&output.stderr) {
        Ok(s) => s.to_string(),
        Err(err) => {
            tracing::warn!(
                "tmux stderr is not valid UTF-8 (first invalid byte at offset {}); using error message instead",
                err.valid_up_to()
            );
            non_utf8_output_message("tmux output", &err)
        }
    };
    Ok(Some(stderr))
}

/// Run a tmux command via argv (no shell involved) and bail on failure with
/// its stderr.
fn run_tmux_command(args: &[&str], context_msg: &str) -> Result<()> {
    match tmux_command_stderr(args) {
        Ok(None) => Ok(()),
        Ok(Some(stderr)) => bail!("{}: {}", context_msg, stderr),
        Err(e) => Err(e.context(context_msg.to_string())),
    }
}

/// Window name that a session window returns to when its name is cleared.
const DEFAULT_TMUX_WINDOW_NAME: &str = "tcode";

/// The tmux pane that runs this process, when tcode runs inside tmux.
fn current_tmux_pane() -> Option<String> {
    std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane| !pane.is_empty())
}

/// Rename the tmux window that holds `pane`. A failure carries the tmux stderr
/// text only, without added context. The `--` separator stops tmux from reading
/// a name that starts with `-` as a flag.
fn rename_tmux_window(pane: &str, name: &str) -> Result<()> {
    let name = escape_tmux_format(name);
    match tmux_command_stderr(&["rename-window", "-t", pane, "--", &name])? {
        Some(stderr) => bail!("{}", stderr.trim_end()),
        None => Ok(()),
    }
}

/// Escape the two sequences that tmux expands in a window name, so the name
/// appears as typed. Other `#` characters need no escape.
fn escape_tmux_format(name: &str) -> String {
    name.replace("#{", "##{").replace("#(", "##(")
}

/// One row of the `tcode sessions` output.
struct SessionListEntry {
    id: String,
    status: String,
    mode: SessionMode,
    name: Option<String>,
    description: Option<String>,
    last_active_at: u64,
}

/// Format one `tcode sessions` row. A missing name or description drops its
/// own part and its separator.
fn session_list_line(entry: &SessionListEntry) -> String {
    let mut line = format!("  {} ({}, {})", entry.id, entry.status, entry.mode.label());
    match (&entry.name, &entry.description) {
        (Some(name), Some(description)) => line.push_str(&format!(" {} - {}", name, description)),
        (Some(name), None) => line.push_str(&format!(" {}", name)),
        (None, Some(description)) => line.push_str(&format!(" {}", description)),
        (None, None) => {}
    }
    line
}

fn initialize_new_session_mode(
    session: &Session,
    requested_mode: SessionMode,
) -> Result<SessionMode> {
    ensure_session_mode_initialized(session.session_dir(), requested_mode)?;
    read_session_mode(session.session_dir())
}

fn session_mode_for_serve(session: &Session, requested_mode: SessionMode) -> Result<SessionMode> {
    if !session.session_meta_file().exists() && !session.conversation_state_file().exists() {
        ensure_session_mode_initialized(session.session_dir(), requested_mode)?;
    }
    read_session_mode(session.session_dir())
}

fn validate_active_runtime_mode(
    session_id: &str,
    info: &SessionRuntimeInfo,
    expected_mode: SessionMode,
) -> Result<()> {
    if info.session_mode != expected_mode {
        bail!(
            "session runtime mode mismatch for {session_id}: persisted mode is {}, active runtime mode is {}",
            expected_mode.label(),
            info.session_mode.label()
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let Cli {
        command,
        session,
        profile,
        container,
        container_runtime,
        no_container,
    } = cli;

    // Helper to require --session flag for subcommands
    let require_session = |opt: Option<String>| -> Result<String> {
        opt.ok_or_else(|| anyhow!("--session=<id> is required for this subcommand"))
    };

    // Helper: load config lazily (only called by branches that need it)
    let load_cfg = || config::load_config(profile.as_deref());

    // Validate container and build ContainerConfig lazily — only called by
    // branches that actually exec into the container (None, Serve, Attach).
    // The Permission branch only needs the container name for display.
    async fn resolve_container_config(
        container: &Option<String>,
        container_runtime: &str,
        no_container: bool,
    ) -> Result<Option<llm_rs::tool::ContainerConfig>> {
        if no_container {
            return Ok(None);
        }
        if let Some(ref name) = *container {
            container::validate_container(name, container_runtime).await?;
            return Ok(Some(container::build_container_config(
                name,
                container_runtime,
            )));
        }
        // Check project-level config for a container setting
        if let Some(project_config) = project_config::load()
            && let Some(ref name) = project_config.container
        {
            let runtime = project_config
                .container_runtime
                .as_deref()
                .unwrap_or("docker");
            container::validate_container(name, runtime).await?;
            return Ok(Some(container::build_container_config(name, runtime)));
        }
        Ok(None)
    }

    match command {
        None => {
            if profile.is_none() && !config::config_file_exists(None) {
                use std::io::IsTerminal;
                if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                    config_wizard::run(None, true)?;
                    return Ok(());
                }
                // Non-TTY: fall through; load_cfg() will surface the hint.
            }
            let config = load_cfg()?;
            let container_config =
                resolve_container_config(&container, &container_runtime, no_container).await?;
            run_unified(
                config,
                profile.as_deref(),
                container_config,
                SessionMode::Normal,
            )
            .await
        }
        Some(Commands::Serve) => {
            let cache_base = session::cache_path()?;
            let session_id = require_session(session)?;
            init_tracing(&session_id);
            let sess = Session::new(session_id.clone())?;
            let socket_path = sess.socket_path();
            let session_mode = match probe_runtime_status(&socket_path).await? {
                RuntimeProbeStatus::Active(info) => {
                    let session_mode = read_session_mode(sess.session_dir())?;
                    validate_active_runtime_mode(&session_id, &info, session_mode)?;
                    let lease = cli_runtime::register_cli_lease(socket_path.clone(), "serve")
                        .await
                        .context("Failed to register serve runtime lease")?;
                    println!(
                        "Session '{}' is already active ({:?}); attached to existing runtime.",
                        session_id, info.owner_kind
                    );
                    cli_runtime::wait_for_runtime_end(socket_path).await;
                    lease.detach().await;
                    return Ok(());
                }
                RuntimeProbeStatus::Unresponsive => {
                    bail!(
                        "session runtime socket at {:?} is unresponsive; another runtime may still be starting",
                        socket_path
                    );
                }
                RuntimeProbeStatus::NoSocket | RuntimeProbeStatus::NoListener => {
                    session_mode_for_serve(&sess, SessionMode::Normal)?
                }
            };
            let config = load_cfg()?;
            init_browser_client(
                config.browser_server_url.clone(),
                config.browser_server_token.clone(),
            )
            .await?;
            let search_engine = parse_search_engine(config.search_engine_str())?;
            tools::set_search_engine(search_engine);
            let container_config =
                resolve_container_config(&container, &container_runtime, no_container).await?;
            let (llm, model, session_usage, token_limit) =
                create_llm(&config, profile.as_deref()).await?;
            let mut chat_options = build_chat_options(&config);
            if let Some(ref effort) = config.reasoning_effort {
                chat_options.reasoning_effort = Some(effort.clone());
            }
            let server = Server::new_with_runtime_options(
                socket_path,
                sess.display_file(),
                sess.status_file(),
                sess.usage_file(),
                sess.effort_file(),
                sess.session_dir().clone(),
                sess.conversation_state_file(),
                llm,
                model,
                chat_options,
                config.max_subagent_depth.unwrap_or(10),
                config.subagent_model_selection.unwrap_or(false),
                session_usage,
                token_limit,
                container_config,
                server::ServerRuntimeOptions {
                    owner_kind: RuntimeOwnerKind::Serve,
                    session_mode,
                    ..server::ServerRuntimeOptions::default()
                },
                config.supports_media,
            );

            // Warm the global module cache so TUI windows started against
            // this session have skill completion available without any
            // per-session copies of the Lua module.
            let (all_skills, warnings) = llm_rs::skill::scan_skills();
            for warning in &warnings {
                tracing::warn!("{}", warning);
            }
            let user_skills: Vec<_> = all_skills
                .into_iter()
                .filter(|s| s.user_invocable)
                .collect();
            let content_hash = content_hash();
            ensure_module_cache(&cache_base, &content_hash)?;
            let module_content = build_skills_module(&user_skills);
            let full_hash = skills_hash(&module_content);
            ensure_skills_module_cache(&cache_base, &full_hash, &module_content)?;

            server.run(None).await
        }
        Some(Commands::Edit { conversation_id }) => {
            let cache_base = session::cache_path()?;
            let session_id = require_session(session)?;
            init_tracing(&session_id);
            let session = Session::new(session_id)?;
            let (all_skills, warnings) = llm_rs::skill::scan_skills();
            for warning in &warnings {
                tracing::warn!("{}", warning);
            }
            let user_skills: Vec<_> = all_skills
                .into_iter()
                .filter(|s| s.user_invocable)
                .collect();
            let module_content = build_skills_module(&user_skills);
            let full_hash = skills_hash(&module_content);
            let lua_dir = ensure_skills_module_cache(&cache_base, &full_hash, &module_content)?;
            let client = EditClient::new(session, lua_dir, conversation_id);
            client.run().await
        }
        Some(Commands::Display { is_subagent }) => {
            let cache_base = session::cache_path()?;
            let session_id = require_session(session)?;
            init_tracing(&session_id);
            let session = Session::new(session_id.clone())?;
            let content_hash = content_hash();
            let lua_dir = ensure_module_cache(&cache_base, &content_hash)?;
            let runtime_dir = lua_dir.clone();
            let client = DisplayClient::new(
                session,
                lua_dir,
                session_id,
                runtime_dir,
                is_subagent,
                profile.clone(),
            );
            client.run().await
        }
        Some(Commands::ToolCall { tool_call_id }) => {
            let cache_base = session::cache_path()?;
            let session_id = require_session(session)?;
            init_tracing(&session_id);
            let session = Session::new(session_id)?;
            let content_hash = content_hash();
            let lua_dir = ensure_module_cache(&cache_base, &content_hash)?;
            let client = ToolCallDisplayClient::new(session, lua_dir, tool_call_id);
            client.run().await
        }
        Some(Commands::CancelTool { tool_call_id }) => {
            let session_id = require_session(session)?;
            let session = Session::new(root_session_id(&session_id))?;
            let msg = protocol::ClientMessage::CancelTool { tool_call_id };
            send_server_message(&session, msg, "Tool cancelled").await
        }
        Some(Commands::CancelConversation { conversation_id }) => {
            let session_id = require_session(session)?;
            let session = Session::new(root_session_id(&session_id))?;
            let msg = protocol::ClientMessage::CancelConversation { conversation_id };
            send_server_message(&session, msg, "Conversation cancelled").await
        }
        Some(Commands::SetName { name, .. }) => {
            let session_id = require_session(session)?;
            if root_session_id(&session_id) != session_id {
                bail!("only root sessions can be named");
            }
            let session = Session::new(session_id)?;
            // tmux keeps the last manual window name, so a clear must set the
            // default text itself.
            let window_name = name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(DEFAULT_TMUX_WINDOW_NAME)
                .to_string();
            send_server_message_strict(&session, protocol::ClientMessage::SetSessionName { name })
                .await?;
            match current_tmux_pane() {
                Some(pane) => {
                    if let Err(e) = rename_tmux_window(&pane, &window_name) {
                        println!("The name was saved, but the tab rename failed: {e}");
                    } else {
                        match probe_runtime_status(&session.socket_path()).await {
                            Ok(RuntimeProbeStatus::Active(info))
                                if session::should_register_live_link(info.owner_kind) =>
                            {
                                if let Err(error) = dash::update_tmux_target_name(
                                    session.session_dir(),
                                    &pane,
                                    &window_name,
                                ) {
                                    tracing::warn!(%error, "Failed to update tmux target after rename");
                                }
                            }
                            Ok(RuntimeProbeStatus::Active(_)) => {}
                            Ok(_) => {
                                tracing::warn!(
                                    "Runtime is no longer active; tmux target was not updated"
                                );
                            }
                            Err(error) => {
                                tracing::warn!(%error, "Failed to check runtime owner for tmux target update");
                            }
                        }
                    }
                }
                None => {
                    tracing::warn!("TMUX_PANE is not set; the tmux window was not renamed");
                }
            }
            Ok(())
        }
        Some(Commands::SetTokenLimit { percent, .. }) => {
            let session_id = require_session(session)?;
            ensure_token_limit_session(&session_id)?;
            let session = Session::new(session_id)?;
            let success_msg = match percent {
                Some(percent) => format!("Token limit set to {percent}%"),
                None => "Token limit cleared".to_string(),
            };
            send_server_message_strict(
                &session,
                protocol::ClientMessage::SetTokenLimit {
                    limit_percent: percent,
                },
            )
            .await?;
            println!("{success_msg}");
            Ok(())
        }
        Some(Commands::Attach) => {
            let config = load_cfg()?;
            let session_id = match session_id_or_pick(session)? {
                Some(id) => id,
                None => return Ok(()),
            };
            if !is_in_tmux() {
                anyhow::bail!(
                    "tcode attach must be run inside tmux.\nRun `tcode serve` to start the server without tmux."
                );
            }
            // Cheap validation before creating anything: no session dir is
            // created and no prompt fires until the id is valid and the
            // session has conversation state to resume (Session::new would
            // create the dir).
            validate_attach_target(&session_id)?;
            // Single non-creating meta read for the whole attach path: the
            // recorded cwd drives both the ensure-on-open index repair and
            // the cross-folder warning. The repair runs unconditionally
            // before the warning check, so even a declined force-attach still
            // repairs the index; it is warn-only and can never block the
            // attach.
            let meta = read_session_meta_non_creating(&session_id)?;
            let recorded_cwd = meta.as_ref().and_then(|m| m.cwd.clone());
            let meta_mode = meta.as_ref().map(|m| m.mode);
            repair_session_index(&session_id, recorded_cwd.as_deref());
            if !confirm_cross_folder_attach(&session_id, recorded_cwd, meta_mode)? {
                return Ok(());
            }
            let sess = Session::new(session_id.clone())?;
            if !sess.conversation_state_file().exists() {
                anyhow::bail!(
                    "No conversation state found for session '{}'. Nothing to resume.",
                    session_id
                );
            }
            let session_mode = read_session_mode(sess.session_dir())?;
            let socket_path = sess.socket_path();
            let runtime_deps = match probe_runtime_status(&socket_path).await? {
                RuntimeProbeStatus::Active(info) => {
                    validate_active_runtime_mode(&session_id, &info, session_mode)?;
                    tracing::info!(
                        owner_kind = ?info.owner_kind,
                        session_id,
                        "attaching to already-active runtime without constructing owner dependencies"
                    );
                    None
                }
                RuntimeProbeStatus::Unresponsive => {
                    bail!(
                        "session runtime socket at {:?} is unresponsive; another runtime may still be starting",
                        socket_path
                    );
                }
                RuntimeProbeStatus::NoSocket | RuntimeProbeStatus::NoListener => {
                    let (llm, model, session_usage, token_limit) =
                        create_llm(&config, profile.as_deref()).await?;
                    let mut chat_options = build_chat_options(&config);
                    if let Some(ref effort) = config.reasoning_effort {
                        chat_options.reasoning_effort = Some(effort.clone());
                    }
                    let container_config =
                        resolve_container_config(&container, &container_runtime, no_container)
                            .await?;
                    Some(RuntimeDependencies {
                        llm,
                        model,
                        chat_options,
                        session_usage,
                        token_limit,
                        container_config,
                    })
                }
            };
            run_unified_with_session(
                sess,
                session_id,
                runtime_deps,
                &config,
                "Attaching to session",
                profile.as_deref(),
            )
            .await
        }
        Some(Commands::Branch { msg_id }) => {
            let session_id = require_session(session)?;
            branch::run_branch(profile.as_deref(), &session_id, msg_id)
        }
        Some(Commands::Sessions) => {
            use std::os::unix::net::UnixStream;
            let sessions = session::list_sessions()?;
            if sessions.is_empty() {
                println!("No sessions in ~/.tcode/sessions/");
            } else {
                let mut entries: Vec<SessionListEntry> = sessions
                    .into_iter()
                    .map(|id| {
                        let session = Session::new(id.clone())?;
                        let status = if UnixStream::connect(session.socket_path()).is_ok() {
                            "active"
                        } else {
                            "inactive"
                        };
                        let meta = fs::read_to_string(session.session_meta_file())
                            .ok()
                            .and_then(|json| serde_json::from_str::<SessionMeta>(&json).ok());
                        let last_active_at =
                            meta.as_ref().and_then(|m| m.last_active_at).unwrap_or(0);
                        let mode = meta.as_ref().map(|m| m.mode).unwrap_or_default();
                        let name = meta.as_ref().and_then(|m| m.name.clone());
                        let description = meta.and_then(|m| m.description);
                        Ok(SessionListEntry {
                            id,
                            status: status.to_string(),
                            mode,
                            name,
                            description,
                            last_active_at,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;

                entries.sort_by_key(|entry| std::cmp::Reverse(entry.last_active_at));

                println!("Sessions:");
                for entry in &entries {
                    println!("{}", session_list_line(entry));
                }
            }
            Ok(())
        }
        Some(Commands::Dash) => dash::run_dash(),
        Some(Commands::Tree) => {
            let session_id = match session_id_or_pick(session)? {
                Some(id) => id,
                None => return Ok(()),
            };
            let session = Session::new(session_id)?;
            tree::run_tree(session)
        }
        Some(Commands::OpenToolCall { tool_call_id }) => {
            let session_id = require_session(session)?;
            let exe = std::env::current_exe().context("Failed to determine current executable")?;
            let exe_str = path_to_str(&exe)?;
            // The inner command is run by tmux via the pane shell, so the exe
            // is shell-quoted for that parse; tmux itself is invoked via argv.
            let inner_cmd = format!(
                "{} --session={} tool-call {}",
                branch::shell_quote(exe_str),
                session_id,
                tool_call_id
            );
            run_tmux_command(
                &["new-window", "-n", "tool-detail", inner_cmd.as_str()],
                "Failed to open tool-call detail window",
            )
        }
        Some(Commands::OpenSubagent { conversation_id }) => {
            let session_id = require_session(session)?;
            let exe = std::env::current_exe().context("Failed to determine current executable")?;
            let exe_str = path_to_str(&exe)?;
            let sa_session = format!("{}/subagent-{}", session_id, conversation_id);
            // `$TMUX_PANE` is expanded by the pane shell; tmux itself is
            // invoked via argv with `;` as the command separator.
            let display_cmd = format!(
                "{} --session={} display --is-subagent; tmux kill-window -t $TMUX_PANE",
                branch::shell_quote(exe_str),
                sa_session
            );
            let edit_cmd = format!(
                "{} --session={} edit --conversation-id={}",
                branch::shell_quote(exe_str),
                sa_session,
                conversation_id
            );
            run_tmux_command(
                &[
                    "new-window",
                    "-n",
                    "subagent",
                    display_cmd.as_str(),
                    ";",
                    "split-window",
                    "-v",
                    "-p",
                    "30",
                    edit_cmd.as_str(),
                ],
                "Failed to open subagent window",
            )
        }
        Some(Commands::Permission) => {
            let session_id = match session_id_or_pick(session)? {
                Some(id) => id,
                None => return Ok(()),
            };
            let session = Session::new(session_id)?;
            permission_ui::run_permission_ui(session, container.clone())
        }
        Some(Commands::ApproveNext) => {
            let session_id = require_session(session)?;
            let session = Session::new(root_session_id(&session_id))?;
            if let Some(0) = permission_ui::approve_all_pending(&session_id, &session.socket_path())
            {
                println!("No pending approvals");
            }
            Ok(())
        }
        Some(Commands::Approve {
            tool,
            key,
            value,
            manage,
            add,
            prompt,
            request_id,
            preview_file_path,
            once_only,
        }) => {
            let session_id = require_session(session)?;
            let session = Session::new(root_session_id(&session_id))?;
            let args = approve_ui::ApproveArgs {
                socket_path: session.socket_path(),
                tool,
                key,
                value,
                manage,
                add,
                prompt,
                request_id,
                preview_file_path: preview_file_path.map(PathBuf::from),
                once_only,
            };
            let result = approve_ui::run_approve(args)?;
            match result {
                approve_ui::ApproveResult::Done => Ok(()),
                approve_ui::ApproveResult::Cancelled => std::process::exit(1),
                approve_ui::ApproveResult::ViewPopup => std::process::exit(10),
            }
        }
        Some(Commands::Browser {
            vnc,
            vnc_port,
            vnc_bind_host,
            vnc_size,
        }) => {
            let options = vnc.then_some(browser_server::vnc::VncOptions {
                bind_host: vnc_bind_host,
                port: vnc_port,
                width: vnc_size.width,
                height: vnc_size.height,
            });
            run_browser(options).await
        }
        Some(Commands::ClaudeAuth) => claude_auth::run(profile.as_deref()).await,
        Some(Commands::OpenaiAuth) => openai_auth::run(profile.as_deref()).await,
        Some(Commands::Config) => config_wizard::run(profile.as_deref(), false),
        Some(Commands::AddWebUser { username, force }) => {
            tcode_web::add_web_user::run(username, force)
        }
        Some(Commands::ProjectConfigPath) => {
            let cwd = std::env::current_dir().context("Failed to get current working directory")?;
            let dir = tcode_runtime::project_config_dir(&cwd)?;
            println!("{}", dir.display());
            Ok(())
        }
        Some(Commands::Remote {
            port,
            host,
            allow_insecure_http,
        }) => {
            // Ordering is load-bearing: init_remote_tracing() MUST run before
            // try_new() so the warnings/advisories emitted inside try_new()
            // are actually delivered.
            init_remote_tracing();

            let container_config =
                resolve_container_config(&container, &container_runtime, no_container).await?;
            let cfg = tcode_web::RemoteConfig::try_new(port)?
                .with_bind_addr(host)
                .with_allow_insecure_http(allow_insecure_http)
                .with_runtime_options(profile.clone(), container_config);
            tcode_web::run(cfg).await
        }
    }
}

/// Initialize a stderr-writing tracing subscriber for the `tcode remote`
/// entry point. The web backend has no session directory, so it does not use
/// the per-session file logging of `init_tracing`.
///
/// Uses `.init()` (not `try_init()`) — `tcode remote` is a fresh process
/// that never had a subscriber installed before this point, so a double-
/// install would be a bug we want to surface loudly.
fn init_remote_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

const DEFAULT_SESSION_LOG_FILTER: &str = "debug,h2=info,reqwest=info,hyper_util=info,rustls=info";

/// Session tracing setup selected by `RUST_LOG`.
enum SessionLogFilter {
    /// No subscriber is installed and no log file is created.
    Disabled,
    /// Install a subscriber with this filter. Boxed because `EnvFilter` is
    /// far larger than the other variants.
    User(Box<EnvFilter>),
    /// `RUST_LOG` is unusable: install `DEFAULT_SESSION_LOG_FILTER`.
    Invalid,
}

impl SessionLogFilter {
    fn resolve(rust_log: Option<&str>) -> Self {
        match rust_log {
            None => Self::Disabled,
            Some(raw) => {
                let trimmed = raw.trim();
                let disabled = trimmed.is_empty()
                    || trimmed
                        .parse::<LevelFilter>()
                        .is_ok_and(|level| level == LevelFilter::OFF);
                if disabled {
                    Self::Disabled
                } else {
                    match EnvFilter::try_new(trimmed) {
                        Ok(filter) => Self::User(Box::new(filter)),
                        Err(_) => Self::Invalid,
                    }
                }
            }
        }
    }
}

/// Filter to install for this process, or `None` when `RUST_LOG` disables
/// session logging. Unusable values fall back to `DEFAULT_SESSION_LOG_FILTER`.
fn session_log_filter() -> Option<EnvFilter> {
    let raw = match std::env::var("RUST_LOG") {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return None,
        Err(std::env::VarError::NotUnicode(_)) => {
            eprintln!(
                "RUST_LOG is not valid Unicode; using {DEFAULT_SESSION_LOG_FILTER} for session logging"
            );
            return Some(EnvFilter::new(DEFAULT_SESSION_LOG_FILTER));
        }
    };
    match SessionLogFilter::resolve(Some(&raw)) {
        SessionLogFilter::Disabled => None,
        SessionLogFilter::User(filter) => Some(*filter),
        SessionLogFilter::Invalid => {
            eprintln!(
                "Ignoring RUST_LOG={raw:?}: not a valid filter; using {DEFAULT_SESSION_LOG_FILTER} for session logging"
            );
            Some(EnvFilter::new(DEFAULT_SESSION_LOG_FILTER))
        }
    }
}

/// Install the session subscriber that appends to `debug.log`. Nothing is
/// logged and no file is created unless `RUST_LOG` asks for it.
fn init_tracing(session_id: &str) {
    let Some(filter) = session_log_filter() else {
        return;
    };
    let log_dir = match session::base_path() {
        Ok(p) => p.join(session_id),
        Err(e) => {
            eprintln!("Failed to determine session base path: {e}");
            return;
        }
    };
    if let Err(e) = fs::create_dir_all(&log_dir) {
        eprintln!("Failed to create log directory {:?}: {}", log_dir, e);
        return;
    }
    let log_file = match fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("debug.log"))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Failed to open debug.log in {:?}: {}", log_dir, e);
            return;
        }
    };
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log_file))
        .with_env_filter(filter)
        .with_ansi(false)
        .init();
}

async fn run_browser(vnc: Option<browser_server::vnc::VncOptions>) -> Result<()> {
    use tools::browser_client::BrowserClient;

    let socket_path = browser_server_socket_path();
    let mut stopped_default_server = false;
    if socket_path.exists() {
        let client = BrowserClient::unix(socket_path.clone())?;
        if client.health_check().await {
            println!("Detected running browser-server; stopping it to free the Chrome profile...");
            if let Err(e) = client.shutdown_server().await {
                eprintln!("Warning: failed to request browser-server shutdown: {e}");
            }
            // Poll until the server stops responding (up to ~5s).
            let mut stopped = false;
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                if !client.health_check().await {
                    stopped = true;
                    break;
                }
            }
            if !stopped {
                anyhow::bail!(
                    "browser-server did not stop within 5s after /shutdown request. \
                     Stop it manually (e.g. `pkill -f browser-server`) and retry."
                );
            }
            println!("Browser-server stopped.");
            stopped_default_server = true;
        }
    }

    let profile = browser_server::browser::chrome_data_dir();
    if stopped_default_server {
        // The stopped server closes Chrome gracefully. Wait until it releases the profile.
        browser_server::browser::wait_for_profile_release(
            &profile,
            std::time::Duration::from_secs(10),
        )
        .await?;
    } else {
        // Another browser-server (possibly on a custom --socket path) can still own
        // the profile. Fail fast with the shared live-lock message.
        browser_server::browser::profile_lock_state(&profile)?.ensure_available(&profile)?;
    }

    match vnc {
        Some(options) => browser_server::vnc::launch_interactive_vnc(options).await,
        None => browser_server::browser::launch_interactive().await,
    }
}

async fn run_unified(
    config: config::TcodeConfig,
    profile: Option<&str>,
    container_config: Option<llm_rs::tool::ContainerConfig>,
    requested_mode: SessionMode,
) -> Result<()> {
    if !is_in_tmux() {
        anyhow::bail!(
            "tcode must be run inside tmux for the unified mode.\nRun `tcode serve` to start the server without tmux."
        );
    }

    let session_id = session::generate_unique_session_id(
        &session::base_path()?,
        None, // CLI has no visibility into web's trash folder
    )?;
    let session = Session::new(session_id.clone())?;
    initialize_new_session_mode(&session, requested_mode)?;
    let (llm, model, session_usage, token_limit) = create_llm(&config, profile).await?;
    let mut chat_options = build_chat_options(&config);
    if let Some(ref effort) = config.reasoning_effort {
        chat_options.reasoning_effort = Some(effort.clone());
    }
    let runtime_deps = Some(RuntimeDependencies {
        llm,
        model,
        chat_options,
        session_usage,
        token_limit,
        container_config,
    });

    run_unified_with_session(
        session,
        session_id,
        runtime_deps,
        &config,
        "Session",
        profile,
    )
    .await
}

struct PaneInfo {
    pane_id: String,
    command: config::PanelCommand,
    focus: bool,
}

/// Recursively create tmux panes for the layout tree.
/// `current_pane` is the tmux pane ID that this node occupies.
/// `spawned_pane_ids` collects IDs of newly created panes so the caller can clean
/// them up if a later step fails.
fn create_layout_panes(
    node: &config::LayoutNode,
    current_pane: &str,
    spawned_pane_ids: &mut Vec<String>,
) -> Result<Vec<PaneInfo>> {
    match node {
        config::LayoutNode::Leaf { command, focus, .. } => Ok(vec![PaneInfo {
            pane_id: current_pane.to_string(),
            command: *command,
            focus: focus.unwrap_or(false),
        }]),
        config::LayoutNode::Split { split, a, b, .. } => {
            let b_size = b
                .size()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "50".to_string());

            let split_flag = match split {
                config::SplitDirection::Horizontal => "-h",
                config::SplitDirection::Vertical => "-v",
            };

            let output = Command::new("tmux")
                .args([
                    "split-window",
                    split_flag,
                    "-d",
                    "-p",
                    &b_size,
                    "-t",
                    current_pane,
                    "-P",
                    "-F",
                    "#{pane_id}",
                    // NOTE: `sleep infinity` is a GNU coreutils extension and
                    // fails immediately on macOS's BSD `sleep`, causing the
                    // freshly-created pane to die before the next split-window
                    // can target it ("can't find pane: %N"). Use a large finite
                    // value (~68 years) which is portable across Linux + macOS.
                    "sleep 2147483647",
                ])
                .output()
                .context("Failed to run tmux split-window")?;

            if !output.status.success() {
                let stderr = match std::str::from_utf8(&output.stderr) {
                    Ok(s) => s.trim().to_string(),
                    Err(err) => {
                        tracing::warn!(
                            "tmux split-window stderr is not valid UTF-8 (first invalid byte at offset {}); using error message instead",
                            err.valid_up_to()
                        );
                        non_utf8_output_message("command output", &err)
                    }
                };
                bail!("tmux split-window failed: {}", stderr);
            }
            let b_pane_id = match std::str::from_utf8(&output.stdout) {
                Ok(s) => s.trim().to_string(),
                Err(err) => {
                    tracing::warn!(
                        "tmux split-window stdout is not valid UTF-8 (first invalid byte at offset {}); treating pane id as empty",
                        err.valid_up_to()
                    );
                    String::new()
                }
            };
            if b_pane_id.is_empty() {
                bail!("tmux split-window did not return a pane ID");
            }
            spawned_pane_ids.push(b_pane_id.clone());

            let mut panes = create_layout_panes(a, current_pane, spawned_pane_ids)?;
            panes.extend(create_layout_panes(b, &b_pane_id, spawned_pane_ids)?);
            Ok(panes)
        }
    }
}

/// Kill all spawned (non-original) tmux panes. Best-effort; errors are ignored.
fn kill_spawned_panes(pane_ids: &[String]) {
    for pane_id in pane_ids {
        Command::new("tmux")
            .args(["kill-pane", "-t", pane_id])
            .output()
            .ok();
    }
}

/// Create layout panes, swap display into the original pane, start commands,
/// and set focus. On any failure the already-created panes are killed before
/// returning the error.
fn setup_layout_panes(
    layout: &config::LayoutNode,
    current_pane_id: &str,
    exe_str: &str,
    session_arg: &str,
) -> Result<Vec<PaneInfo>> {
    let mut spawned_pane_ids: Vec<String> = Vec::new();

    let mut panes = match create_layout_panes(layout, current_pane_id, &mut spawned_pane_ids) {
        Ok(p) => p,
        Err(e) => {
            kill_spawned_panes(&spawned_pane_ids);
            return Err(e);
        }
    };

    // Ensure display pane is in the original pane (where we have saved stdio FDs)
    let display_idx = panes
        .iter()
        .position(|p| p.command == config::PanelCommand::Display)
        .ok_or_else(|| anyhow!("no display panel in layout"))?;

    if panes[display_idx].pane_id != current_pane_id {
        let orig_idx = panes
            .iter()
            .position(|p| p.pane_id == current_pane_id)
            .ok_or_else(|| anyhow!("original pane not found in layout"))?;

        let output = Command::new("tmux")
            .args([
                "swap-pane",
                "-d",
                "-s",
                &panes[display_idx].pane_id,
                "-t",
                current_pane_id,
            ])
            .output()
            .context("Failed to run tmux swap-pane")?;

        if !output.status.success() {
            let stderr = match std::str::from_utf8(&output.stderr) {
                Ok(s) => s.to_string(),
                Err(err) => {
                    tracing::warn!(
                        "tmux swap-pane stderr is not valid UTF-8 (first invalid byte at offset {}); using error message instead",
                        err.valid_up_to()
                    );
                    non_utf8_output_message("command output", &err)
                }
            };
            kill_spawned_panes(&spawned_pane_ids);
            bail!("tmux swap-pane failed: {}", stderr);
        }

        // Swap pane IDs in our records (commands stay, pane positions swapped)
        let display_pane_id = panes[display_idx].pane_id.clone();
        panes[display_idx].pane_id = current_pane_id.to_string();
        panes[orig_idx].pane_id = display_pane_id;
    }

    // Start real commands in non-display panes
    for pane in &panes {
        if pane.command == config::PanelCommand::Display {
            continue; // display runs in-process in the caller
        }
        let cmd = match pane.command {
            config::PanelCommand::Edit => {
                format!("{} {} edit", branch::shell_quote(exe_str), session_arg)
            }
            config::PanelCommand::Tree => {
                format!("{} {} tree", branch::shell_quote(exe_str), session_arg)
            }
            config::PanelCommand::Permission => {
                let inner = format!(
                    "{} {} permission",
                    branch::shell_quote(exe_str),
                    session_arg
                );
                format!(
                    "bash -c '{} 2>&1; ret=$?; if [ $ret -ne 0 ]; then echo \"[permission pane exited with code $ret — press Enter to close]\"; read; fi'",
                    inner.replace('\'', "'\\''")
                )
            }
            config::PanelCommand::Display => unreachable!(),
        };
        let output = Command::new("tmux")
            .args(["respawn-pane", "-k", "-t", &pane.pane_id, &cmd])
            .output();
        match output {
            Ok(o) if !o.status.success() => {
                tracing::warn!(
                    "failed to start {} pane in {}: stderr bytes {:?}",
                    pane.command,
                    pane.pane_id,
                    o.stderr
                );
            }
            Err(e) => {
                tracing::warn!("failed to start {} pane: {e}", pane.command);
            }
            _ => {}
        }
    }

    // Set focus
    let focus_pane = panes.iter().find(|p| p.focus).or_else(|| {
        panes
            .iter()
            .find(|p| p.command == config::PanelCommand::Edit)
    });
    if let Some(fp) = focus_pane
        && let Err(e) = Command::new("tmux")
            .args(["select-pane", "-t", &fp.pane_id])
            .output()
    {
        tracing::warn!("failed to focus pane: {e}");
    }

    Ok(panes)
}

fn cleanup_non_display_panes(panes: &[PaneInfo]) {
    for pane in panes {
        if pane.command == config::PanelCommand::Display {
            continue;
        }
        if let Err(e) = Command::new("tmux")
            .args(["kill-pane", "-t", &pane.pane_id])
            .output()
        {
            tracing::debug!("failed to kill {} pane {}: {e}", pane.command, pane.pane_id);
        }
    }
}

struct RuntimeDependencies {
    llm: Box<dyn LLM>,
    model: String,
    chat_options: ChatOptions,
    session_usage: Option<auth::SessionUsage>,
    token_limit: Option<auth::TokenLimit>,
    container_config: Option<llm_rs::tool::ContainerConfig>,
}

struct OwnedRuntime {
    handle: tokio::task::JoinHandle<()>,
    owner_token: String,
}

enum RuntimeMode {
    Owner(OwnedRuntime),
    Attached(RuntimeOwnerKind),
}

fn new_owner_token() -> String {
    format!(
        "{}{}{}{}",
        session::generate_session_id(),
        session::generate_session_id(),
        session::generate_session_id(),
        session::generate_session_id()
    )
}

async fn shutdown_owned_runtime(session: &Session, owned: OwnedRuntime) {
    let OwnedRuntime {
        mut handle,
        owner_token,
    } = owned;
    match tcode_runtime::bootstrap::send_socket_message(
        session.socket_path(),
        &protocol::ClientMessage::AuthorizedShutdown { owner_token },
    )
    .await
    {
        Ok(Some(protocol::ServerMessage::Ack)) | Ok(None) => {}
        Ok(Some(protocol::ServerMessage::Error { message })) => {
            tracing::warn!(message, "owner shutdown was rejected");
        }
        Ok(Some(other)) => tracing::debug!(?other, "unexpected owner shutdown response"),
        Err(e) => tracing::warn!(error = %e, "failed to send owner shutdown request"),
    }

    match tokio::time::timeout(Duration::from_secs(5), &mut handle).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "runtime task join failed during shutdown"),
        Err(_) => {
            tracing::warn!("runtime task did not finish after owner shutdown request; aborting");
            handle.abort();
        }
    }
}

/// Shared entry point for unified mode: redirects stdio, initializes tracing,
/// starts the server, creates tmux panes, and waits for the display to exit.
#[allow(clippy::too_many_arguments)]
async fn run_unified_with_session(
    session: Session,
    session_id: String,
    runtime_deps: Option<RuntimeDependencies>,
    config: &config::TcodeConfig,
    label: &str,
    profile: Option<&str>,
) -> Result<()> {
    let cache_base = session::cache_path()?;
    let max_subagent_depth = config.max_subagent_depth.unwrap_or(10);
    let subagent_model_selection = config.subagent_model_selection.unwrap_or(false);
    let browser_server_url = config.browser_server_url.clone();
    let browser_server_token = config.browser_server_token.clone();
    let search_engine = parse_search_engine(config.search_engine_str())?;
    let layout = config
        .layout
        .clone()
        .unwrap_or_else(config::LayoutNode::default_layout);

    let original_stdout =
        tty_stdio::redirect_output_to_files(&session.stdout_log(), &session.stderr_log());
    tty_stdio::write_to_terminal(original_stdout, &format!("{}: {}\n", label, session_id));

    init_tracing(&session_id);

    // Initialize browser client (before tool registration)
    init_browser_client(browser_server_url, browser_server_token).await?;
    tools::set_search_engine(search_engine);

    let socket_path = session.socket_path();
    // One meta read for the whole start path: the mode gates the server and the
    // stored name renames the tmux window.
    let session_meta = read_session_meta(session.session_dir())?;
    let session_mode = session_meta
        .as_ref()
        .map(|meta| meta.mode)
        .unwrap_or_default();

    let exe_path =
        std::env::current_exe().context("Failed to determine current executable path")?;
    let exe_str = path_to_str(&exe_path)?;
    let session_arg = match profile {
        Some(p) => format!("-p {} --session={}", branch::shell_quote(p), session_id),
        None => format!("--session={}", session_id),
    };

    // Capture current pane ID before starting/attaching runtime so failures do not leak leases.
    let current_pane_id = current_tmux_pane()
        .ok_or_else(|| anyhow!("TMUX_PANE not set — cannot determine current tmux pane"))?;

    let runtime_mode = match probe_runtime_status(&socket_path).await? {
        RuntimeProbeStatus::Active(info) => {
            validate_active_runtime_mode(&session_id, &info, session_mode)?;
            tracing::info!(
                owner_kind = ?info.owner_kind,
                session_id,
                "attached to existing runtime"
            );
            RuntimeMode::Attached(info.owner_kind)
        }
        RuntimeProbeStatus::Unresponsive => {
            bail!(
                "session runtime socket at {:?} is unresponsive; another runtime may still be starting",
                socket_path
            );
        }
        RuntimeProbeStatus::NoSocket | RuntimeProbeStatus::NoListener => {
            let RuntimeDependencies {
                llm,
                model,
                chat_options,
                session_usage,
                token_limit,
                container_config,
            } = runtime_deps.ok_or_else(|| {
                anyhow!(
                    "session runtime is not active; cannot attach without owner runtime dependencies"
                )
            })?;
            let owner_token = new_owner_token();
            let server = Server::new_with_runtime_options(
                socket_path.clone(),
                session.display_file(),
                session.status_file(),
                session.usage_file(),
                session.effort_file(),
                session.session_dir().clone(),
                session.conversation_state_file(),
                llm,
                model,
                chat_options,
                max_subagent_depth,
                subagent_model_selection,
                session_usage,
                token_limit,
                container_config,
                server::ServerRuntimeOptions {
                    owner_kind: RuntimeOwnerKind::Cli,
                    owner_shutdown_token: owner_token.clone(),
                    session_mode,
                    ..server::ServerRuntimeOptions::default()
                },
                config.supports_media,
            );

            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let handle = tokio::spawn(async move {
                if let Err(e) = server.run(Some(ready_tx)).await {
                    eprintln!("[Server] Error: {}", e);
                }
            });

            match ready_rx.await {
                Ok(Ok(())) => RuntimeMode::Owner(OwnedRuntime {
                    handle,
                    owner_token,
                }),
                Ok(Err(e)) => {
                    handle.abort();
                    match probe_runtime_status(&socket_path).await? {
                        RuntimeProbeStatus::Active(info) => {
                            validate_active_runtime_mode(&session_id, &info, session_mode)?;
                            RuntimeMode::Attached(info.owner_kind)
                        }
                        RuntimeProbeStatus::NoSocket
                        | RuntimeProbeStatus::NoListener
                        | RuntimeProbeStatus::Unresponsive => {
                            return Err(e.context("Server failed to start"));
                        }
                    }
                }
                Err(_) => {
                    handle.abort();
                    match probe_runtime_status(&socket_path).await? {
                        RuntimeProbeStatus::Active(info) => {
                            validate_active_runtime_mode(&session_id, &info, session_mode)?;
                            RuntimeMode::Attached(info.owner_kind)
                        }
                        RuntimeProbeStatus::NoSocket
                        | RuntimeProbeStatus::NoListener
                        | RuntimeProbeStatus::Unresponsive => {
                            return Err(anyhow::anyhow!("Server task terminated unexpectedly"));
                        }
                    }
                }
            }
        }
    };

    let lease = match cli_runtime::register_cli_lease(socket_path.clone(), "unified").await {
        Ok(lease) => lease,
        Err(e) => {
            if let RuntimeMode::Owner(owned) = runtime_mode {
                shutdown_owned_runtime(&session, owned).await;
            }
            return Err(e.context("Failed to register unified runtime lease"));
        }
    };

    // Warm the global module cache with the skills variant before spawning
    // TUI panes, so display and tool-call windows resolve the plain entry
    // from the cache without any per-session copies.
    let (all_skills, warnings) = llm_rs::skill::scan_skills();
    for warning in &warnings {
        tracing::warn!("{}", warning);
    }
    let user_skills: Vec<_> = all_skills
        .into_iter()
        .filter(|s| s.user_invocable)
        .collect();
    let content_hash = content_hash();
    ensure_module_cache(&cache_base, &content_hash)?;
    let module_content = build_skills_module(&user_skills);
    let full_hash = skills_hash(&module_content);
    ensure_skills_module_cache(&cache_base, &full_hash, &module_content)?;

    let panes = match setup_layout_panes(&layout, &current_pane_id, exe_str, &session_arg) {
        Ok(p) => p,
        Err(e) => {
            lease.detach().await;
            if let RuntimeMode::Owner(owned) = runtime_mode {
                shutdown_owned_runtime(&session, owned).await;
            }
            return Err(e.context("Failed to set up layout"));
        }
    };

    // Rename after the layout step, which respawns panes, and before the
    // display child starts. A failed rename never blocks the session.
    if let Some(name) = session_meta.as_ref().and_then(|meta| meta.name.as_deref())
        && let Err(e) = rename_tmux_window(&current_pane_id, name)
    {
        tracing::warn!(session_id, error = %e, "failed to rename the tmux window");
    }

    let owner_kind = match &runtime_mode {
        RuntimeMode::Owner(_) => RuntimeOwnerKind::Cli,
        RuntimeMode::Attached(owner_kind) => *owner_kind,
    };
    if session::should_register_live_link(owner_kind)
        && let Err(error) = dash::write_tmux_target(session.session_dir(), &current_pane_id)
    {
        tracing::warn!(session_id, %error, "Failed to write tmux target");
    }

    // Display runs as child process with saved original stdio FDs. The exe and
    // args are passed via argv (no shell), so no quoting is needed.
    let (stdin, stdout, stderr) = match tty_stdio::get_original_stdio() {
        Some(stdio) => stdio,
        None => {
            cleanup_non_display_panes(&panes);
            lease.detach().await;
            if let RuntimeMode::Owner(owned) = runtime_mode {
                shutdown_owned_runtime(&session, owned).await;
            }
            return Err(anyhow!("Failed to get original stdio fds"));
        }
    };

    // Build argv explicitly: `session_arg` is a shell-command string (correct
    // for tmux respawn-pane/new-window), but the display child is spawned via
    // argv with no shell, so `-p <profile>` must be separate elements.
    let mut display_cmd = Command::new(exe_str);
    if let Some(p) = profile {
        display_cmd.arg("-p").arg(p);
    }
    display_cmd.arg(format!("--session={}", session_id));
    display_cmd
        .arg("display")
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    let mut display_child = match display_cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            cleanup_non_display_panes(&panes);
            lease.detach().await;
            if let RuntimeMode::Owner(owned) = runtime_mode {
                shutdown_owned_runtime(&session, owned).await;
            }
            return Err(e).context("Failed to spawn display process");
        }
    };

    let display_pid: i32 = display_child.id().try_into().unwrap_or(-1);
    let result = {
        let wait_handle = tokio::task::spawn_blocking(move || display_child.wait());
        tokio::select! {
            result = wait_handle => {
                result.unwrap_or_else(|e| Err(std::io::Error::other(e)))
            }
            _ = tokio::signal::ctrl_c() => {
                if display_pid > 0 {
                    nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(display_pid),
                        nix::sys::signal::Signal::SIGTERM,
                    ).ok();
                }
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "interrupted by Ctrl+C"))
            }
        }
    };

    // Clean up panes and release this CLI client's runtime lease/lifecycle role.
    cleanup_non_display_panes(&panes);

    lease.detach().await;

    if let RuntimeMode::Owner(owned) = runtime_mode {
        shutdown_owned_runtime(&session, owned).await;
    }

    match result {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(()),
        Err(e) => {
            tty_stdio::write_error_to_terminal(&format!("Error: {:?}", e));
            Err(anyhow::anyhow!(e).context("Display process failed"))
        }
    }
}
