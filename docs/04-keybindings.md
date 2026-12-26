# tcode Keybinding Reference

tcode's display and edit panes are neovim instances, so all your normal neovim keybindings work there (navigation, search with `/`, visual mode, etc.). The panes themselves are managed by tmux, so use your tmux prefix (default `Ctrl-b`) to switch between panes (e.g., `Ctrl-b o` to cycle, `Ctrl-b <arrow>` to move directionally).

The keybindings below are tcode-specific additions on top of neovim and tmux.

## Display View

The display view shows the conversation output (assistant messages, tool calls, thinking blocks, subagent blocks).

| Key | Context | Action |
|-----|---------|--------|
| `o` | Thinking block | Toggle expand/collapse of thinking content |
| `o` | Subagent block | Open subagent display in a new tmux window |
| `o` | Tool call block | Open tool call detail in a new tmux window |
| `Ctrl-k` | Running subagent | Cancel the subagent conversation (with confirmation popup) |
| `Ctrl-k` | Running tool call | Cancel the tool call (with confirmation popup) |
| `Ctrl-c` | Anywhere | Cancel the entire conversation (with confirmation popup) |
| `Ctrl-p` | Anywhere | Open pending tool approvals one by one |
| `gb` | User message | Branch the conversation at that user message (clone history up to it into a new session in a new tmux tab, in the source session's working directory) |
| `gl` | Anywhere | Set the token usage limit (opens a one-line input with the current limit; an empty input or `0` clears the limit) |
| `gn` | Anywhere | Name the session (opens a one-line input with the current name; an empty input removes the name) |
| `q` | Anywhere | Quit |

Context is determined by cursor position using extmarks. `Ctrl-k` checks for a subagent under the cursor first, then falls back to a tool call. A `[Ctrl-k to cancel]` hint is shown on tool and subagent labels while they are running and removed when they finish. `Ctrl-c` reads the root conversation ID and cancels it, cascading to all running tools and child subagents. `Ctrl-p` loops through pending tool approvals via tmux popups. `gb` is available only in the main display (not subagent displays) and only on user-message rows; elsewhere it reports "not on a user message". Branches are fully independent sessions opened with the same config profile as the source display, in the source session's working directory; branching from another directory is rejected. `gn` runs in the main display and the edit view only (not in subagent views); it saves the name in the session, and the current tmux tab takes the same name. `gl` runs in the main display and the edit view only (not in subagent views); it opens a one-line input titled `Token usage limit (1-100; empty clears)` with the current limit for `claude-oauth` and `open-ai-oauth` sessions, `Enter` saves and `Esc` cancels, an empty input or `0` clears the limit, and the setting is for the session only (lost when the server stops).

## Edit View

The edit view is the input area where the user composes messages to send.

| Key | Mode | Action |
|-----|------|--------|
| `Enter` | Insert | Send message |
| `Ctrl-s` | Normal | Send message |
| `Ctrl-j` | Insert | Insert newline at cursor |
| `Ctrl-p` | Normal/Insert | Open pending tool approvals one by one |
| `gl` | Normal | Set the token usage limit (opens a one-line input with the current limit; an empty input or `0` clears the limit) |
| `gn` | Normal | Name the session (opens a one-line input with the current name; an empty input removes the name) |
| `Tab` | Insert | Expand `/skill`, show completion popup, or insert tab |

## Tree View

The tree view shows a hierarchical tree of subagents and tool calls.

| Key | Action |
|-----|--------|
| `j` / `Down` | Move down |
| `k` / `Up` | Move up |
| `Space` | Toggle collapse/expand |
| `Enter` / `o` | Open detail in new tmux window |
| `Ctrl-k` | Cancel selected subagent (running or idle) |
| `f` | Toggle filter (running only / all) |
| `q` | Quit |

## Session Picker

The session picker appears when a command such as `tcode attach` needs a session and `--session <id>` was not provided. The default view is sorted by last activity time. Press `/` to search conversation history. A session whose name matches the query is listed first. The other results show session metadata plus a highlighted snippet from the best matching message.

| Key | Context | Action |
|-----|---------|--------|
| `j` / `Down` | Default/search | Move down |
| `k` / `Up` | Default/search | Move up |
| `/` | Default | Start search |
| Printable chars | Search | Append to search query |
| `Backspace` | Search | Delete the last query character |
| `Enter` | Default/search | Select highlighted session |
| `Esc` | Search | Clear search and return to default view |
| `q` / `Esc` | Default | Cancel picker |
| `Ctrl-C` | Default/search | Cancel picker |

## Permission View

The permission view shows tool permissions organized by key, with their current status (pending, granted).

| Key | Action |
|-----|--------|
| `j` / `Down` | Move down |
| `k` / `Up` | Move up |
| `Space` | Toggle collapse/expand |
| `Enter` / `o` on pending permission | Open approval popup |
| `Enter` / `o` on granted permission | Open management popup (revoke) |
| `Enter` / `o` on key node | Open add-permission popup |
| `f` | Toggle filter (pending only / all) |
| `q` | Quit |

Pressing `Enter` or `o` behaves differently depending on what is selected. On a pending permission, it opens a tmux popup with approval options. On a granted permission, it opens a management popup to revoke that permission. On a key node, it opens an add-permission popup where the user can either enter a specific value or grant a wildcard (`*`) permission, then choose between session or project scope.

## Approval Popup

The approval popup appears as a tmux popup and has several modes depending on context.

### Approval mode (pending permissions)

**Phase 1 -- menu:**

| Key | Action |
|-----|--------|
| `1` | Allow once |
| `2` | Allow for session |
| `3` | Allow for project (persisted) |
| `4` | Deny (proceed to Phase 2 for optional reason) |
| `q` / `Esc` | Cancel |

**Phase 2 -- deny reason** (only when `4` was chosen in Phase 1):

| Key | Action |
|-----|--------|
| Printable chars | Append to reason input (500 char max) |
| `Backspace` (non-empty) | Delete last character |
| `Backspace` (empty) | Go back to Phase 1 |
| `Enter` | Deny — empty / whitespace-only input denies without a reason |
| `Esc` | Go back to Phase 1 |
| `Ctrl-C` | Cancel the popup |

The reason, if given, is appended to the permission-denied error itself, so the same text appears verbatim in the tool output you see in the main display **and** in what the agent receives — letting the agent react intelligently (e.g. picking a different tool) instead of just re-prompting. See [docs/07-permissions.md](07-permissions.md#denying-with-a-reason) for details.

### Management mode (granted permissions)

| Key | Action |
|-----|--------|
| `r` | Revoke permission |
| `q` / `Esc` | Cancel |

### Add-permission mode

**Phase 1 -- choose value type:**

| Key | Action |
|-----|--------|
| `1` | Enter a specific value (proceed to Phase 2) |
| `2` | Allow all values (`*`) -- skip straight to Phase 3 |
| `Esc` / `Ctrl-C` | Cancel |

**Phase 2 -- enter value** (only when `1` was chosen in Phase 1):

| Key | Action |
|-----|--------|
| Printable chars | Append to value input |
| `Backspace` (non-empty) | Delete last character |
| `Backspace` (empty) | Go back to Phase 1 |
| `Enter` | Confirm value, proceed to Phase 3 |
| `Esc` / `Ctrl-C` | Cancel |

Typing a literal `*` is rejected with an inline error — use Phase 1 option `[2]` for wildcards instead.

**Phase 3 -- choose scope:**

| Key | Action |
|-----|--------|
| `2` | Allow for session |
| `3` | Allow for project (persisted) |
| `Backspace` | Go back (to Phase 1 if wildcard, Phase 2 if specific value) |
| `q` / `Esc` / `Ctrl-C` | Cancel |
