# Remote Web UI

`tcode remote` starts the browser-based tcode UI and backend. It serves both the single-page web app and `/api/...` routes from the same origin.

Use it when you want to access tcode from a browser instead of the tmux/neovim UI, or when you want a remote/web-only research server.

## Quick start on localhost

First, create a web user:

```sh
tcode add-web-user alice
```

You'll be prompted for a password and a trash directory. The user, a hashed password, and the trash path are stored in `~/.tcode/web-users.toml`.

Then start the server:

```sh
tcode remote --port 8080
```

Open:

```text
http://127.0.0.1:8080/
```

Log in with the username and password you chose.

The default bind address is `127.0.0.1`, so this command is intended for same-machine browser access or use through a trusted tunnel. The examples use `127.0.0.1`; if you choose another loopback hostname such as `localhost`, use that hostname consistently in the browser because cookies and same-origin checks are origin-specific.

The server requires `~/.tcode/web-users.toml` to exist with at least one user. If the file is missing or empty, the server exits with an error.

## Command reference

```sh
tcode [global flags] remote --port <port> [options]
```

Common examples:

```sh
# Localhost only
tcode remote --port 8080

# Use a config profile
tcode -p work remote --port 8080

# Bind on all interfaces, for use behind a reverse proxy or trusted network boundary
tcode remote --host 0.0.0.0 --port 8080
```

Remote-specific flags:

| Flag | Description |
|------|-------------|
| `--port <port>` | TCP port to bind. Required. `0` is rejected; choose a concrete port. |
| `--host <ip>` | IP address to bind. Defaults to `127.0.0.1`. Use `0.0.0.0` or `::` only when intentionally exposing the server beyond localhost. |
| `--allow-insecure-http` | Omit the `Secure` cookie attribute for plain HTTP. Opt in only for local loopback development; use HTTPS for exposed deployments. |

Relevant global flags:

| Flag | Description |
|------|-------------|
| `-p <profile>` | Load `~/.tcode/config-<profile>.toml` instead of the default config. |
| `-c <container>` / `--container <container>` | In remote sessions, run bash commands inside an existing Docker/Podman container. File tools still operate on the host. See [Configuration: Container Mode](02-configuration.md#container-mode). |
| `--container-runtime <runtime>` | Container runtime CLI for `-c/--container`: `docker` (default) or `podman`. Requires `-c/--container`. |
| `--no-container` | Force no container, even if `-c/--container` or project config specifies one. Conflicts with `-c/--container`. |

`--session <id>` is a global flag for terminal/tmux session commands. It is not used by `tcode remote`: the web server lists and creates sessions through the browser UI instead of attaching to one startup session.

## Users and login sessions

`tcode remote` uses per-user accounts with argon2id-hashed passwords stored in `~/.tcode/web-users.toml`.

Create users before starting the server:

```sh
tcode add-web-user alice
```

You'll be prompted for a password interactively. The password is never echoed and never stored in shell history. Run the command again to add more users:

```sh
tcode add-web-user bob
```

The resulting file looks like this:

```toml
# ~/.tcode/web-users.toml
[users.alice]
password_hash = "$argon2id$v=19$m=65536,t=3,p=4$..."
session_dir = "/home/alice/.tcode/sessions"
trash_dir = "/home/alice/.tcode/trash"

[users.bob]
password_hash = "$argon2id$v=19$m=65536,t=3,p=4$..."
session_dir = "/home/bob/.tcode/sessions"
trash_dir = "/home/bob/.tcode/trash"
```

Notes:

- Passwords shorter than 8 characters are rejected by `tcode add-web-user`.
- Login sends `POST /api/auth/login` with `{"username": "...", "password": "..."}`.
- Successful login returns an HTTP-only `tcode_session` cookie with a 7-day max age.
- Server-side login sessions are in memory. Restarting `tcode remote` invalidates existing browser logins.
- Each user has a `trash_dir` for deleted sessions. The server validates it exists and is writable at startup.

## Security model

`tcode remote` does not provide built-in TLS. It starts a plain HTTP server.

Safe defaults:

- Binds to `127.0.0.1` unless you pass `--host`.
- Uses `Secure`, `HttpOnly`, `SameSite=Strict` auth cookies by default.
- Applies same-origin checks to write routes.
- Serves the web app with restrictive browser security headers, including a CSP and `frame-ancestors 'none'`.

When exposing beyond localhost:

1. Use strong passwords for all web users.
2. Prefer HTTPS through a reverse proxy, SSH tunnel, or other trusted tunnel/proxy.
3. Bind intentionally, for example `--host 0.0.0.0`, only when the network path is protected.

For HTTPS reverse proxies, preserve the original `Host` header and set either `X-Forwarded-Proto: https` or `Forwarded: proto=https`. tcode uses these headers when checking request origins for login/logout and other write routes. Proxy paths unchanged so `/api/...` and browser routes stay on the same origin.

### Plain HTTP access

For default loopback access such as `http://127.0.0.1:8080/`, browsers generally treat loopback origins as secure enough for local development behavior.

If your browser does not round-trip `Secure` cookies on loopback HTTP during
local development, explicitly opt in while keeping the loopback bind:

```sh
tcode remote --host 127.0.0.1 --port 8080 --allow-insecure-http
```

This sends the password and session cookie over cleartext HTTP; it does not
add TLS. Keep this override local and use HTTPS for exposed deployments.

## Web UI capabilities

After login, the browser UI can:

- list existing sessions and show each session's status, mode (`normal` or `web-only`), name, and description when available
- create a new conversation, optionally with an initial prompt
- stream the live conversation timeline and token/usage/status updates
- send follow-up messages to root conversations and subagents
- open subagent views and tool-call detail views
- cancel active conversations, subagents, and tool calls
- mark a subagent as done when it has completed its reply
- review pending permission requests and allow or deny them from the permission modal
- move sessions to trash from the Manage Conversations page

Normal remote sessions have the same local/container capabilities as terminal tcode sessions, so permission prompts and grants have the same security meaning. The current browser UI focuses on resolving pending permission requests; the backend API also exposes permission add/revoke endpoints for clients and integrations.

The backend API is documented in [`tcode-web/api.md`](../tcode-web/api.md). It includes auth endpoints, session lifecycle endpoints, file-shaped read/stream endpoints, subagent and tool-call endpoints, conversation/tool cancellation, and permission APIs.

## Web session mode

All sessions created through the web UI are web-only sessions — no flag is needed. The browser remote server does not create or expose normal (filesystem/shell) sessions.

In web-only mode:

- New sessions are created as web-only sessions.
- Project-local instructions such as `CLAUDE.md` or `AGENTS.md` are not loaded.
- No current working directory is captured.
- Local filesystem, shell, edit, grep/glob, LSP, and skill tools are not registered.
- Available tools are limited to:
  - `current_time`
  - `web_search`
  - `web_fetch`
  - `subagent`
  - `continue_subagent`
- `web_fetch` hostname permissions are auto-granted (a session-scoped wildcard `web_fetch > hostname > *`). The grant appears in the permission tree and can be revoked at any time.

This makes the web remote server safe for remotely exposed browser access. Normal sessions with local/container capabilities are available only through the terminal/tmux UI.

## Logging

`tcode remote` writes tracing output to stderr, so it becomes your console or container logs.

The default level is `info`, which covers startup, lifecycle, warning, and error messages. Per-event tool and subagent activity is logged at `debug` and is hidden by default; set `RUST_LOG=debug` to include it:

```sh
RUST_LOG=debug tcode remote --port 8080
```

`tcode remote` does not create `debug.log`. Per-session log files belong to terminal/tmux sessions; see [Configuration: Debug logging](02-configuration.md#debug-logging).

## Configuration and data paths

`tcode remote` uses the same config and data locations as the terminal UI:

| Data | Location |
|------|----------|
| Default config | `~/.tcode/config.toml` |
| Profile config | `~/.tcode/config-<profile>.toml` |
| Web users | `~/.tcode/web-users.toml` |
| OAuth tokens | `~/.tcode/auth/` |
| Sessions | `~/.tcode/sessions/` |
| Trash | `~/.tcode/trash/` (per-user, configured in `web-users.toml`) |
| Browser-server socket | `~/.tcode/browser-server.sock` |
| Browser profile | `~/.tcode/chrome/` (or `~/snap/<name>/common/.tcode-chrome/` for snap packages) |

Provider API keys can be stored in the config file or passed via environment variables:

| Provider | Environment variable |
|----------|----------------------|
| Claude API-key mode | `ANTHROPIC_API_KEY` |
| OpenAI API-key mode | `OPENAI_API_KEY` |
| OpenRouter | `OPENROUTER_API_KEY` |

OAuth providers use token files under `~/.tcode/auth/`; use the same profile for auth and runtime.

## Browser tools

`web_search` and `web_fetch` use `browser-server` and Chromium/Chrome.

By default, tcode auto-starts a sibling `browser-server` binary and talks to it through:

```text
~/.tcode/browser-server.sock
```

The browser profile is persistent (see
[Profile location](06-browser.md#profile-location) for the snap-aware
path):

```text
~/.tcode/chrome/
```

Use this command outside remote mode to open the persistent profile interactively and log in to services such as Google or Kagi:

```sh
tcode browser
```

Do not use the same browser profile concurrently from multiple browser-server or `tcode browser` processes. A live lock stops the launch with an error that names the owner PID. tcode removes a stale lock from a process that no longer runs by itself, with a warning.

You can also configure a remote browser-server with `browser_server_url` and `browser_server_token` in `config.toml`; see [Configuration: Browser Server](02-configuration.md#browser-server).

## Frontend serving

Installed release binaries and `install-from-source.sh` builds embed the web frontend into the `tcode` binary.

Development builds without `--features tcode/bundled-frontend` serve files from:

```text
tcode-web/frontend/dist
```

If that directory is missing, API routes can still work, but browser UI routes return `404`. Build the frontend first:

```sh
cd tcode-web/frontend
npm ci
npm run build
```

## Docker web-only deployment

These commands use rootless Podman on Linux. Only the build command needs
the repository root. Setup and runtime can use any working directory. The
`$(pwd)/...` bind sources below are examples relative to your current
directory. Replace them with your own existing absolute host directory
paths, and use the same sources for setup and runtime. Keep the container
target paths unchanged.

The `--userns=keep-id:uid=1000,gid=1000` option maps your host user and group
to the image's default `tcode` UID/GID of `1000:1000`. Keep the default
`TCODE_UID` and `TCODE_GID` build arguments for these Podman commands. The
bind mounts keep their host ownership.

Configuration and at least one web user are required before the server can
start. If your dedicated directories already contain valid configuration
and users with the paths in step 3, go to step 4.

### 1. Build the image

Run the build command from the repository root:

```sh
podman build -f Dockerfile-WebUI --build-arg GIT_HASH="$(git rev-parse --short HEAD)" -t localhost/tcode-remote:latest .
```

The image includes the VNC packages. VNC does not start automatically.

### 2. Select dedicated state directories

Select existing dedicated host directories for configuration, the browser
profile, and sessions. These source paths are examples:

- `./tcode-config` -> `/home/tcode/.tcode`: configuration, web users, and auth files.
- `./browser-profile` -> `/home/tcode/.tcode/chrome`: persistent browser profile.
- `./web-sessions` -> `/home/tcode/.tcode/sessions`: sessions and session trash.

If you need new directories, this optional example creates them under your
current directory, together with Alice's session and trash subdirectories:

```sh
mkdir -p -m 700 ./tcode-config ./browser-profile ./web-sessions
mkdir -p -m 700 ./web-sessions/alice ./web-sessions/.trash/alice
```

The parent config mount comes first. The two child mounts intentionally
replace its `chrome` and `sessions` directories. All three host directories
must be writable by your host user and exclusive to this deployment,
including during setup. Never mount your live host `~/.tcode` or original
browser profiles. Start with an empty, dedicated browser profile and use
VNC in step 5 to log in. Keep other containers and browser processes away
from these directories while this deployment uses them.

On SELinux hosts, use `:rw,Z` in place of `:rw` on each of these three bind
mounts if private container labels are required. Apply labels only to these
dedicated directories. Use the same mount options for setup and runtime.

### 3. Configure tcode and create a web user

Run these commands one at a time before starting the server. Use your
selected absolute host paths in all three bind mounts. Skip the `config`
command if `config.toml` in your selected config directory is already
configured.

```sh
podman run --rm -it --init \
  --userns=keep-id:uid=1000,gid=1000 \
  -v "$(pwd)/tcode-config:/home/tcode/.tcode:rw" \
  -v "$(pwd)/browser-profile:/home/tcode/.tcode/chrome:rw" \
  -v "$(pwd)/web-sessions:/home/tcode/.tcode/sessions:rw" \
  localhost/tcode-remote:latest config

podman run --rm -it --init \
  --userns=keep-id:uid=1000,gid=1000 \
  -v "$(pwd)/tcode-config:/home/tcode/.tcode:rw" \
  -v "$(pwd)/browser-profile:/home/tcode/.tcode/chrome:rw" \
  -v "$(pwd)/web-sessions:/home/tcode/.tcode/sessions:rw" \
  localhost/tcode-remote:latest add-web-user alice
```

The config wizard writes `/home/tcode/.tcode/config.toml`, which is
`config.toml` in your selected host config directory
(`./tcode-config/config.toml` in the example). Complete provider configuration
and authentication in this mounted config directory. See
[Configuration](02-configuration.md#providers) and the
[CLI reference](03-commands.md) for provider and authentication details.

For `add-web-user`, choose a password and explicitly enter these
container-visible paths at the directory prompts:

- `session_dir`: `/home/tcode/.tcode/sessions/alice`
- `trash_dir`: `/home/tcode/.tcode/sessions/.trash/alice`

The default session directory is `/home/tcode/tcode-sessions/alice`, which
is outside the bind mounts. The paths above keep both sessions and trash
in your selected host sessions directory (`./web-sessions` in the example).
Ensure it contains the `alice` and `.trash/alice` subdirectories. They must
exist and be accessible and writable by the container user when the server
starts. The optional commands in step 2 create these subdirectories for
the example sources.

The user and paths are stored in `/home/tcode/.tcode/web-users.toml`, which
is `web-users.toml` in your selected host config directory. Use separate
session and trash subdirectories for each additional user.

### 4. Run the server

```sh
podman run --rm --init --name tcode-remote \
  --userns=keep-id:uid=1000,gid=1000 \
  -p 127.0.0.1:8080:8080 \
  -p 127.0.0.1:6080:6080 \
  -v "$(pwd)/tcode-config:/home/tcode/.tcode:rw" \
  -v "$(pwd)/browser-profile:/home/tcode/.tcode/chrome:rw" \
  -v "$(pwd)/web-sessions:/home/tcode/.tcode/sessions:rw" \
  localhost/tcode-remote:latest
```

Open `http://127.0.0.1:8080/` and log in. Both ports are published only on
host loopback. If local HTTP login requires insecure cookies, append
`remote --host 0.0.0.0 --port 8080 --allow-insecure-http` after the image name;
keep the loopback port mappings.

To update an existing container, rebuild the image and recreate the container;
the `latest` tag does not update a running container automatically. The bind
mounts keep the configuration, browser profile, sessions, and trash after
the container is removed.

### 5. Set up logins with VNC

In another terminal, start the VNC browser inside the running container:

```sh
podman exec -it tcode-remote \
  /usr/local/bin/docker-entrypoint.sh browser --vnc --vnc-bind-host 0.0.0.0
```

Open this URL on the host:

```text
http://127.0.0.1:6080/vnc.html?autoconnect=true&resize=scale&path=websockify
```

The noVNC page has no authentication. Anyone who can reach it can control
the browser and its logged-in accounts. `--vnc-bind-host 0.0.0.0` allows the
container port mapping to reach noVNC. Keep the host publication on
`127.0.0.1:6080:6080`. Use local access or a user-managed tunnel.

VNC mode reuses the profile at `/home/tcode/.tcode/chrome`. The browser
profile bind mount keeps the profile after the container stops.
VNC mode stops the default local browser-server and holds the profile while
you log in. Avoid `web_search` and `web_fetch` calls during this session.
The next tool call removes a stale lock from a killed session by itself,
with a warning. A live Chromium process that uses the profile stops the
launch with an error that names the owner PID. Never use this profile from
two browser processes at the same time.

When done, press Ctrl+C in the terminal that runs `podman exec`. Chromium
closes and saves the profile before VNC stops. Wait for the saved-session
message and command exit. The remote web UI stays running, and its next web
tool call can restart the browser-server with the saved logins. If shutdown
reports an error, profile changes may not be saved.

### Docker alternative

For conventional Linux Docker without user-namespace remapping, build from
the repository root as your non-root host user:

```sh
docker build -f Dockerfile-WebUI \
  --build-arg GIT_HASH="$(git rev-parse --short HEAD)" \
  --build-arg TCODE_UID="$(id -u)" --build-arg TCODE_GID="$(id -g)" \
  -t tcode-remote:latest .
```

These build arguments match the container user to your host UID/GID. Use
the three dedicated host directories selected in step 2. For both setup
commands in step 3, use `docker run`, remove
`--userns=keep-id:uid=1000,gid=1000`, and use the image
`tcode-remote:latest`. Keep the same three bind mounts and container-visible
session and trash paths. Run only one deployment at a time against these
directories.

Then start the server:

```sh
docker run --rm --init --name tcode-remote \
  -p 127.0.0.1:8080:8080 \
  -p 127.0.0.1:6080:6080 \
  -v "$(pwd)/tcode-config:/home/tcode/.tcode:rw" \
  -v "$(pwd)/browser-profile:/home/tcode/.tcode/chrome:rw" \
  -v "$(pwd)/web-sessions:/home/tcode/.tcode/sessions:rw" \
  tcode-remote:latest
```

Start VNC from another terminal:

```sh
docker exec -it tcode-remote \
  /usr/local/bin/docker-entrypoint.sh browser --vnc --vnc-bind-host 0.0.0.0
```

Use the same noVNC URL and Ctrl+C shutdown steps as in step 5. Keep both
port mappings on host loopback.
