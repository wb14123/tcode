# Configuration Reference

## Config File Location

tcode stores configuration in TOML files under `~/.tcode/`:

- **Default config:** `~/.tcode/config.toml`
- **Profile configs:** `~/.tcode/config-<profile>.toml` — selected with `tcode -p <profile>`

Profiles are fully self-contained. They do not inherit from the default config. Any fields omitted from a config file fall back to built-in defaults.

Config files are created by the `tcode config` interactive wizard, which prompts for `provider` and then only the credentials/endpoint fields relevant to that provider. API-key providers prompt for `base_url` and `api_key`; OAuth providers and Bedrock skip those prompts. All other options (`model`, `subagent_*`, `browser_server_*`, `search_engine`, `[layout]`) are written as commented-out lines in the generated file — open the file in your editor and uncomment the ones you want to customize.

- **First launch.** If `~/.tcode/config.toml` does not exist and stdin/stdout are both TTYs, running `tcode` (with no profile) automatically launches the wizard, writes the file, prints the absolute path, and exits. Re-run `tcode` to start a session.
- **Explicit invocation.** Run `tcode config` any time to create the default config, or `tcode -p <profile> config` to write `~/.tcode/config-<profile>.toml`. Running `tcode config` against an existing file is a **hard error** — to regenerate, delete the file first and re-run the wizard.
- **File permissions.** On Unix the wizard writes the file with `0600` permissions via a temp-file + rename dance, so a crash or Ctrl-C mid-wizard does not leave a partial file at the real path.
- **Missing config file.** If the target file does not exist and tcode cannot auto-launch the wizard (a profile is specified, or a non-TTY context such as CI or a piped stdin), tcode exits with an error naming the absolute path and the exact command to run — `tcode config` for the default config, or `tcode -p <profile> config` for a profile.

See [03-commands.md](03-commands.md#tcode-config) for the full `tcode config` command reference.

## CLI Flags

```
tcode                          # start with default config
tcode -p work                  # start with ~/.tcode/config-work.toml
tcode --session <id> attach    # attach to existing session
tcode -c my-container          # run bash commands inside a Docker container
tcode -c my-container --container-runtime podman  # same, using Podman
tcode --no-container            # force no container, override project config
```

| Flag | Description |
|------|-------------|
| `-p <profile>` | Load a specific config profile |
| `--session <id>` | Target a specific session |
| `-V`, `--version` | Print version and git commit |
| `-c <name>`, `--container <name>` | Run bash commands inside a running container (see [Container Mode](#container-mode)) |
| `--container-runtime <runtime>` | Container runtime CLI: `docker` (default) or `podman`. Requires `-c`. |
| `--no-container` | Force no container, even if project config (`~/.tcode/projects/<hash>/config.toml`) specifies one. Conflicts with `-c`. |

All other settings live in the config file.

## Debug logging

Tracing output from every tcode process of a session - unified startup (`tcode`, `tcode attach`), `serve`, `display`, `edit`, `tool-call`, and subagent panes - is appended to `~/.tcode/sessions/<session-id>/debug.log` only when `RUST_LOG` enables logging. `debug.log` for a subagent pane lives in its `subagent-<conv_id>/` directory. By default no log file is created and tracing output is discarded.

`RUST_LOG` accepts `EnvFilter` directives, comma-separated with no spaces after the commas:

```sh
RUST_LOG=debug tcode                # debug level
RUST_LOG=info tcode                 # info level
RUST_LOG=tcode_runtime=debug tcode  # module directive
```

- An invalid value prints a warning and falls back to the built-in filter (`debug`, with `h2`, `reqwest`, `hyper_util`, and `rustls` capped at `info`). The log file is still created. In a terminal/tmux session stderr is already redirected by this point, so the warning lands in `stderr.log`.
- `RUST_LOG=off` (or `0`) and an empty value disable logging: no file is created.
- An exported `RUST_LOG` applies to every session, so each session creates and appends to its own `debug.log`. Unset it to disable per-session logging.

`stdout.log` and `stderr.log` in the session directory are raw process output redirects, not structured tracing logs.

## Session Modes

Normal sessions are the default for the terminal/tmux UI. They load project context, register the local filesystem and shell tools, and honor project instructions such as `CLAUDE.md` or `AGENTS.md`.

Web sessions are always web-only. The `tcode remote` web server creates only web-only sessions — no flag is needed. Web-only sessions register only these tools:

- `current_time`
- `web_search`
- `web_fetch`
- `subagent`
- `continue_subagent`

When the provider supports image generation (OpenAI providers only), both web-only and normal sessions also register the `generate_image` tool.

They do not register shell commands, local file tools (`read`, `write`, `edit`, `grep`, `glob`), LSP, or skills, and they do not load project-local `CLAUDE.md` or `AGENTS.md` instructions.

`web_fetch` hostname permissions are auto-granted in web-only sessions (a session-scoped wildcard `web_fetch > hostname > *`). The grant appears in the permission tree and can be revoked.

The mode is stored as session metadata. Existing sessions keep their original mode when attached or resumed.

## Full Config Reference

`provider` is required — there is no default. A config file missing the `provider` line causes tcode to exit with an error listing the valid values.

```toml
provider = "claude"              # REQUIRED. claude | claude-oauth | open-ai | open-ai-oauth | open-router | bedrock
                                 # "claude" is strictly API-key mode. "claude-oauth"
                                 # is its own provider — loads tokens from
                                 # `tcode claude-auth` and ignores api_key / env var.
                                 # "open-ai-oauth" works the same way for OpenAI,
                                 # using tokens from `tcode openai-auth`.
                                 # "bedrock" uses AWS credential and region resolution.
api_key = ""                     # optional. Empty string and omitting the line behave
                                 # identically: both fall back to the provider env var
                                 # (see Providers table), then to "" (no auth) if the
                                 # env var is also unset. Ignored when provider is
                                 # "claude-oauth", "open-ai-oauth", or "bedrock".
model = "claude-opus-4-6"        # defaults per provider
base_url = ""                    # defaults per provider; ignored by bedrock
aws_region = ""                  # optional for bedrock. Defaults to AWS config/env,
                                 # then us-east-1
bedrock_endpoint = ""            # optional custom Bedrock Runtime endpoint
max_subagent_depth = 10
subagent_model_selection = false
browser_server_url = ""          # remote browser-server URL (TCP mode)
browser_server_token = ""        # bearer token for remote browser-server
search_engine = "google"         # kagi | google
supports_media = false            # set to true if your model supports visual/media input (images, PDFs)
reasoning_effort = "xhigh"      # optional. minimal | low | medium | high | xhigh | max. Defaults to "xhigh".
                                 # Controls how much effort the model spends on reasoning/thinking.
                                 # Not all values are supported by all providers — unsupported values
                                 # produce an API error so you can adjust.
                                 # Omit the key entirely for the default.
max_tokens = 16000               # optional. Override max output tokens. Omit for automatic
                                 # model-specific limits (e.g. 128K for Claude Opus 4.6+, 384K
                                 # for DeepSeek V4 Pro, 64K for Claude Sonnet/Haiku).  OpenAI
                                 # providers ignore this field when omitted and let the API
                                 # decide.
                                 # Set to a lower value to cap output; set to a higher value
                                 # only if the model supports more than the automatic limit.
connect_timeout_secs = 30       # TCP connect timeout in seconds. Applies to Claude, OpenAI, and
                                 # OpenRouter providers (Bedrock uses AWS SDK timeouts).
                                 # Defaults to 30 if omitted.
request_timeout_secs = 120      # max seconds between SSE events before the stream is considered
                                 # stalled and the request is retried. Defaults to 120 if omitted.
max_retries = 3                 # max retry attempts for failed LLM requests (0 = no retry).
                                 # Only retries when no content (text or tool calls) has been
                                 # received yet — partial responses are never retried.
                                 # Defaults to 3 if omitted.
image_model = "gpt-image-2"     # optional. Model used by the generate_image tool. Defaults to
                                 # "gpt-image-2". Only applies to OpenAI providers
                                 # (open-ai / open-ai-oauth); other providers do not register
                                 # the generate_image tool.

```

## Providers

| Provider      | Config value    | Env Variable          | Default Model                         | Default Base URL                         |
|---------------|-----------------|-----------------------|---------------------------------------|------------------------------------------|
| Claude        | `claude`        | `ANTHROPIC_API_KEY`   | `claude-opus-4-6`                     | `https://api.anthropic.com`              |
| Claude OAuth  | `claude-oauth`  | *(none — OAuth-only)* | `claude-opus-4-6`                     | `https://api.anthropic.com`              |
| OpenAI        | `open-ai`       | `OPENAI_API_KEY`      | `gpt-5.5`                             | `https://api.openai.com/v1`              |
| OpenAI OAuth  | `open-ai-oauth` | *(none — OAuth-only)* | `gpt-5.4`                             | `https://chatgpt.com/backend-api/codex`  |
| OpenRouter    | `open-router`   | `OPENROUTER_API_KEY`  | `deepseek/deepseek-r1`                | `https://openrouter.ai/api/v1`           |
| AWS Bedrock   | `bedrock`       | AWS credential chain  | `us.anthropic.claude-opus-4-6-v1`     | Region-based Bedrock Runtime endpoint    |

`claude-oauth` ignores both `api_key` in the config file and `$ANTHROPIC_API_KEY` in the environment — it authenticates exclusively via the tokens written by `tcode claude-auth`. Likewise, `open-ai-oauth` ignores `api_key` and `$OPENAI_API_KEY` — it authenticates via the tokens written by `tcode openai-auth`. `bedrock` ignores `api_key` and `base_url`; it uses the AWS SDK credential chain and resolves the Bedrock Runtime endpoint from `aws_region`, AWS region environment/config, or the `us-east-1` fallback. Use `bedrock_endpoint` only for a custom Bedrock Runtime endpoint such as a VPC endpoint.

OAuth token files are profile-aware, matching config files:
- no profile: `~/.tcode/auth/claude_tokens.json` and `~/.tcode/auth/openai_tokens.json`
- profile `work`: `~/.tcode/auth/claude_tokens-work.json` and `~/.tcode/auth/openai_tokens-work.json`

There is no fallback from a profile-specific OAuth token file to the unsuffixed default file. If you run `tcode -p work ...`, you must also authenticate with `tcode -p work claude-auth` or `tcode -p work openai-auth` for that profile.

**API-key resolution.** For the three API-key providers (`claude`, `open-ai`, `open-router`), tcode resolves the credential in this order: (1) a non-empty `api_key` in the config file, (2) otherwise a non-empty value from the provider's environment variable, (3) otherwise the empty string, which is passed through to the HTTP client as-is. tcode no longer errors at startup on a missing API key — if neither source is set, the first LLM call inside the TUI fails with an HTTP 401/403 from the provider. This is convenient for self-hosted endpoints that do not require auth and a minor nuisance otherwise.

**Claude Pro/Max subscribers** can use their subscription credits via the API instead of paying for API usage separately. In the `tcode config` wizard, choose **`claude-oauth`** instead of **`claude`**. The wizard skips both the base URL and API-key prompts and writes `provider = "claude-oauth"` to the config file — this is a distinct provider value, not a wizard-level label. After the wizard exits, run `tcode claude-auth` to complete OAuth (or `tcode -p <profile> claude-auth` if you created a profile-specific config). At runtime the `claude-oauth` provider loads tokens from the matching profile-aware token file and ignores `api_key` and `$ANTHROPIC_API_KEY` entirely, so there is no need to unset the env var.

**OpenAI Codex / ChatGPT Pro subscribers** can use their subscription via OAuth in the same way. In the `tcode config` wizard, choose **`open-ai-oauth`** instead of **`open-ai`**. The wizard skips both the base URL and API-key prompts and writes `provider = "open-ai-oauth"` to the config file. After the wizard exits, run `tcode openai-auth` to complete OAuth (or `tcode -p <profile> openai-auth` if you created a profile-specific config). At runtime the `open-ai-oauth` provider loads tokens from the matching profile-aware token file and ignores `api_key` and `$OPENAI_API_KEY` entirely.

**Migration note.** Earlier versions of tcode treated `provider = "claude"` with no `api_key` and no `$ANTHROPIC_API_KEY` as an implicit fallback to OAuth. That fallback is gone: `provider = "claude"` is now strictly API-key mode. If you were relying on the implicit fallback, edit your config and change the line to `provider = "claude-oauth"`.

## Rate-limit waiting

`claude-oauth` and `open-ai-oauth` sessions do not fail immediately when the subscription hits its rate limit. Instead of retrying with the short backoff, tcode waits until the limit resets and then retries:

- The reset moment comes from the failing response when that response carries one (Claude `anthropic-ratelimit-unified-*` headers, OpenAI Codex `x-codex-*` headers or a `usage_limit_reached` body, `retry-after` for both).
- Otherwise tcode falls back to the subscription usage endpoint that also feeds the status-bar usage display, and waits for the latest reset among the windows that are exhausted.
- There is no upper bound on the wait — a 7-day window can mean waiting for days. One transcript line states the local date and time the limit resets (the retry follows a few seconds later), and the status bar shows the same while the wait runs. The wait is cancelable with the normal cancel key, which ends the turn as cancelled.
- One wait consumes one `max_retries` attempt; a successful request starts the next one with a fresh retry budget.

If neither the response nor the usage endpoint reports a reset, tcode falls back to the normal short-backoff retry and then fails. To stop a wait, cancel the turn with the normal cancel key — there is no separate setting to disable waiting. `max_retries = 0` disables retrying and rate-limit waiting entirely. Only clients that report a reset schedule can wait — the subscription providers `claude-oauth` and `open-ai-oauth`; the API-key providers (`claude`, `open-ai`), `open-router` and `bedrock` never wait and keep the short backoff.

## Token usage limit

A `claude-oauth` or `open-ai-oauth` session can hold its own usage limit. The limit is an integer from 1 to 100 and applies to that session only. Set or clear it with the `gl` key in the display or edit view, or with `tcode set-token-limit` (see [03-commands.md](03-commands.md#tcode-set-token-limit)). Other providers (`claude`, `open-ai`, `open-router`, `bedrock`) do not support a limit.

- **Status line.** With limit `80`, the usage text on the right side of the status line shows the limit beside the usage percentage: `10%/80% used, resets in 2h 13m`. The OpenAI rate-limited prefix keeps its position: `⚠ RATE LIMITED — 85%/80% used, resets in 1h`. With no limit the usage text does not change. When there is no usage text (for example `no usage data`, or no usage data has arrived yet), no percentage and no limit are shown. `<session_dir>/usage.txt` keeps its current text; the limit is composed in the neovim status line.
- **Displayed window.** The check and the status line use the same window: `5h` for Claude and `primary` for OpenAI. The percentage is rounded to the nearest integer before it is shown and before it is compared with the limit.
- **Request check.** Before each LLM request, tcode reads the usage percentage of the displayed window. When the usage percentage is at or above the limit, tcode waits for the reset of that window. The check covers the main conversation and all subagents, and each attempt and each tool round, because they share the account quota. Auxiliary one-off LLM calls (image generation and the bash command auto-review) do not run the check.
- **Usage endpoint requests.** The status line poll queries the usage endpoint every 5 minutes and the limit check reuses that lookup, so the limit check does not poll the endpoint on its own. A limit check can therefore use usage data that is up to 5 minutes old. A check after a wait reads fresh data, and a lookup that is already in flight is shared. While the provider reports a rate limit, the rate-limit retry path can query the endpoint sooner.
- **Wait.** The wait uses the same calculation as the rate-limit wait: minimum 1 second, 2 seconds margin, and up to 2 seconds of jitter. When the wait ends, tcode reads fresh usage data and checks again. If the usage is still at or above the limit, tcode waits again for the new reset. A limit wait does not use a `max_retries` attempt, so `max_retries = 0` does not disable it.
- **Messages.** While a conversation waits, its status shows `Token limit 80% reached; retrying at 2026-12-25 14:03` and the transcript shows `► [Token limit 80% reached (usage 85%); retrying at 2026-12-25 14:03 (in 2h 13m)]`. The main conversation and each subagent show their own row. The provider rate-limit text (`Rate limited; retrying at ...`) does not change.
- **Cancel.** Cancel the turn with the normal cancel key. The turn ends as cancelled, as with a rate-limit wait.
- **Fail open.** If the usage lookup fails, returns no data, or returns no future reset time, the request goes through and tcode logs a warning. A failed lookup is cached for the same 5 minutes.
- **Limit changes.** A new limit applies to the next request. A running request continues. An active token-limit wait ends and the check runs again at once: the request goes out when the new limit allows it, and a new wait starts when it does not. A new limit does not interrupt a provider rate-limit wait, which still ends at its reset or at a cancel.
- **No persistence.** The limit is kept in memory only and is lost when the server stops; the server clears `<session_dir>/token_limit.txt` at startup. There is no config file default, no account-wide limit across sessions, and no `/limit` slash command. The web UI does not show the limit.

## Layout Configuration

The layout defines how tmux panes are arranged using a binary split tree. Each node is either a **split** (with children `a` and `b`) or a **command** (a leaf pane).

- **Split directions:** `horizontal` (left/right) or `vertical` (top/bottom).
- **Sizes** are percentages. Sibling sizes must add up to 100. The root node has no `size`.
- **Available commands:** `display`, `edit`, `tree`, `permission`.
- The layout must contain exactly one `display` pane, at least one `edit` pane, and at most one pane with `focus = true`.

Default layout:

```toml
[layout]
split = "horizontal"

  [layout.a]
  split = "vertical"
  size = 70

    [layout.a.a]
    command = "display"
    size = 70

    [layout.a.b]
    command = "edit"
    size = 30
    focus = true

  [layout.b]
  split = "vertical"
  size = 30

    [layout.b.a]
    command = "tree"
    size = 50

    [layout.b.b]
    command = "permission"
    size = 50
```

This produces a two-column layout: the left column (70%) holds the display pane above and edit pane below; the right column (30%) holds the tree pane above and permission pane below.

## Browser Server

By default, tcode auto-manages a local browser-server process communicating via Unix socket at `~/.tcode/browser-server.sock`. Multiple tcode sessions share the same server instance, and it exits automatically after 5 minutes of inactivity.

For a remote browser-server, set both fields in your config:

```toml
browser_server_url = "http://remote-host:9222"
browser_server_token = "your-bearer-token"
```

See [06-browser.md](06-browser.md) for browser setup details.

## Container Mode

The `-c`/`--container` flag enables container sandbox mode. When active, the bash tool executes commands inside the specified Docker or Podman container via `docker exec` (or `podman exec`), while all file tools (read, write, edit, grep, glob) continue operating on the host filesystem.

```sh
tcode -c my-dev-container
tcode -c my-dev-container --container-runtime podman
```

### Project-level container config

You can also store the container name and runtime in `~/.tcode/projects/<hash>/config.toml` so you don't have to pass `-c` every time:

```toml
# ~/.tcode/projects/<hash>/config.toml
container = "my-dev-container"
container_runtime = "podman"   # optional, defaults to "docker"
```

Use `tcode project-config-path` to discover the exact path for your current working directory.

When this file exists, running `tcode` (without `-c`) automatically uses the configured container. The `-c` flag still takes precedence over the file, and `--no-container` disables the container entirely regardless of the file.

**Requirements:**

- The container must already be running -- tcode does not start, stop, or restart containers.
- The project directory must be mounted at the same absolute path inside the container (e.g., `-v /home/user/project:/home/user/project`).
- Bash must be available inside the container.

**Startup validation:** On launch, tcode checks that the runtime CLI is available, the container is running, bash works inside it, and the project directory is mounted at the correct path. If any check fails, tcode exits with a descriptive error.

For help creating a compatible development container, use the [Dev Container Setup Prompt](10-dev-container-setup-prompt.md). It covers Dockerfile and script generation, persistent dependency caches, and isolation from host build outputs.

**Behavior changes in container mode:**

- Bash commands run as your host UID/GID inside the container when using Docker, or as root (`0:0`) when using Podman. With rootless Podman (the default), container root maps to your host user, so files created on the shared mount are still owned by you. If you run rootful Podman, files created by container commands will be owned by root instead.
- Only the `HOME` environment variable is forwarded; the container provides its own environment.
- The system prompt tells the agent that bash commands execute inside the container and file tools operate on the host.
- The permission UI annotates tool names: `bash (in container X)` for the bash tool and `(outside container)` for all other tools.

## Project instructions (CLAUDE.md / AGENTS.md)

Place a `CLAUDE.md` or `AGENTS.md` file in your project root to inject custom instructions into every normal-mode conversation. The file content is appended to the system prompt automatically. Web-only sessions do not load project instructions.

**Location:** `<project-root>/AGENTS.md` (preferred), falling back to `<project-root>/CLAUDE.md`

**Behavior:**

- `AGENTS.md` takes precedence: when both files exist, only `AGENTS.md` is loaded. `CLAUDE.md` is used only when `AGENTS.md` is absent.
- Loaded every time the system prompt is built in normal sessions (both root agent and subagents). Web-only sessions never load either file.
- The entire file content is appended to the end of the system prompt.
- If the file doesn't exist, it is silently skipped.
- An unreadable file (invalid UTF-8, permission error) fails the session start with a clear error naming the file — there is no silent skip and no fallback to the other file.
- No size limit is enforced — keep it concise for best results.

Example `CLAUDE.md`:

```markdown
# Project Notes

- This project uses parking_lot instead of std::sync.
- Always run `cargo fmt` after making changes.
- Prefer returning Result over unwrap in production code.
```

## Skills

Skills are reusable instruction sets the agent can load on demand via a tool call in normal sessions. Unlike project instruction files such as `CLAUDE.md` or `AGENTS.md` (which are always present in the normal-mode system prompt), skills are only loaded when the agent decides they are relevant. Web-only sessions do not scan skills or register the skill tool.

**Directory structure:**

```
<skill-dir>/
  my-skill/
    SKILL.md
    helper.sh        # optional companion files
  another-skill/
    SKILL.md
```

**Scan locations (first match wins):**

1. `<project-root>/.tcode/skills/`
2. `<project-root>/.agents/skills/`
3. `<project-root>/.claude/skills/`
4. `~/.tcode/skills/`
5. `~/.agents/skills/`
6. `~/.claude/skills/`

If the same skill name appears in multiple directories, the first one found is used and duplicates produce a warning.

**SKILL.md format:** Markdown with optional YAML frontmatter:

```markdown
---
name: my-skill
description: One-line summary shown in skill listings
when_to_use: Guidance for the agent on when to invoke this skill
disable-model-invocation: false    # optional, default false. When true, the agent cannot auto-invoke this skill
user-invocable: true               # optional, default true. When false, hides from the / menu
---

Detailed instructions go here.

Use ${CLAUDE_SKILL_DIR} to reference the skill's own directory.
```

**Key details:**

- **Name:** Defaults to the directory name if not set in frontmatter. Capped at 100 characters.
- **`user-invocable`:** When true (the default), the skill appears in the edit buffer `/` completion menu. Type `/skill-name` + Tab to expand the skill body into the edit buffer. When false, the skill is hidden from the `/` menu and can only be invoked by the agent via the skill tool. This replaces the old `[shortcuts]` config section — each user-invocable skill acts as a customizable text-expansion template.
- **`disable-model-invocation`:** When true, the agent's skill tool excludes this skill. The LLM cannot auto-invoke it. When false (the default), the agent can load the skill via the skill tool. Combine with `user-invocable: true` for a user-only text-expansion skill that the agent never sees.
- **Interaction:** The two fields are independent. Setting `user-invocable: true` + `disable-model-invocation: true` creates a user-only shortcut (visible in `/` menu, invisible to the agent). Setting both to `false` creates an agent-only skill (hidden from `/` menu, available to the LLM). The default (`user-invocable: true`, `disable-model-invocation: false`) makes the skill available both to the agent and the user.
- **Companion files:** Each skill directory can include up to 10 additional files (non-recursive). These are listed alongside the skill content when loaded.
- **`${CLAUDE_SKILL_DIR}`:** Replaced with the absolute path to the skill directory at load time, useful for referencing companion scripts or data files.
- **Registration:** Skills are scanned once at startup. The `skill` tool is only registered if at least one agent-available skill is found.

## Migrating from Shortcuts to Skills

The `[shortcuts]` config section is removed. Skills with `user-invocable: true` replace it with the same `/name` + Tab expansion UX. To migrate each shortcut, create a skill directory and SKILL.md file.

**Example migration.** This old config:

```toml
[shortcuts]
brainstorm = "This is a brainstorm. Do not implement anything."
plan = """\
  Design and plan first. Do not implement or change any code before I confirm. \
  Ask me questions if there is anything not clear."""
```

Becomes two skill files:

`~/.tcode/skills/brainstorm/SKILL.md`:
```markdown
---
description: Brainstorm to clarify requirements and features
user-invocable: true
disable-model-invocation: true
---
This is a brainstorm. Do not implement anything.
Ask me questions if there is anything not clear.
```

`~/.tcode/skills/plan/SKILL.md`:
```markdown
---
description: Design and plan first, then implement
user-invocable: true
disable-model-invocation: true
---
Design and plan first. Do not implement or change any code before I confirm.
Ask me questions if there is anything not clear.
```

Set `disable-model-invocation: true` to prevent the agent from loading these as skill tool calls — they are user-invoked text expansion only. For new tcode installs, there are no built-in skills; create your own to match your workflow.

**Breaking change:** Existing `config.toml` files with a `[shortcuts]` section will fail to parse. Remove the `[shortcuts]` section from your config file after migrating to skills.
