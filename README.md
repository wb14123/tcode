# tcode

A terminal-based coding agent powered by neovim and tmux.

<p align="center">
  <img src="assets/demo.gif" alt="demo"/>
</p>

## Features

- **Built on neovim and tmux**. Your keybindings, plugins, and muscle memory carry over.
  - Tree-sitter syntax highlighting and render-markdown support in the display pane
  - Configurable tmux pane layout (display, edit, tree, permissions — arrange however you like)
- **Subagent tree view** — see all subagents and tool calls in a live hierarchy, open any subagent's conversation, cancel running ones
- **Session picker scoped to the current folder** — `tcode attach` opens a picker showing sessions in the current folder (Tab toggles all sessions) and can search prior conversation history with ranked snippets, including Chinese text
- **Conversation branching** — press `gb` on any user message to fork the conversation at that point into a new independent session in a new tab, keeping the original untouched
- **Permission dashboard** — see every permission the agent currently has at a glance, approve or revoke individually, with session and project-level persistence
- Headless Chrome for web search and web fetch — log in with your own accounts (Kagi, Google, etc.)
- **Web-only mode** — start with `tcode --web-only` for browser-backed research without local filesystem or shell tools
- **Remote Web UI** — run `tcode remote` to use tcode from a browser, including conversations, subagents, tool-call views, cancellation, and permission approvals
- **Container mode** — opt-in Docker/Podman sandbox for bash commands (`tcode -c <container>`), file tools stay on the host
- Token usage tracking per conversation and subagent
- **Powered by llm-rs**, a standalone LLM library built from scratch for this project:
  - Provider-agnostic trait with streaming — currently supports Claude, OpenAI, and OpenRouter
  - `#[tool]` proc macro for defining tools from plain function signatures
  - Conversation manager with multi-turn subagents and cancellation

### Features on Roadmap

* Branching from the web UI.
* Conversation compacting.
* More provider supports, like Gemini, Codex subscription etc.


## Quick Start

Install the latest release:

```sh
curl -sSL https://raw.githubusercontent.com/wb14123/tcode/refs/heads/master/install.sh | sh
```

Verify it works:

```sh
tcode --version
```

Then follow the [Getting Started](docs/01-getting-started.md) guide for prerequisites, configuration, and a walkthrough of the UI.

More user docs:

- [Configuration](docs/02-configuration.md) — config file reference, providers, layout, skills
- [Commands](docs/03-commands.md) — full CLI reference
- [Keybindings](docs/04-keybindings.md) — display, edit, tree, and permission views
- [Neovim Setup](docs/05-neovim.md) — render-markdown, tree-sitter, plugin compatibility
- [Browser Setup](docs/06-browser.md) — Chrome setup for web tools
- [Permissions](docs/07-permissions.md) — permission system, scopes, and config
- [Remote Web UI](docs/08-remote.md) — run `tcode remote` locally, expose it safely, or deploy the web-only Docker image
- [Dev Container Setup Prompt](docs/10-dev-container-setup-prompt.md) - reusable prompt for tcode-compatible containers, dependency caching, and build isolation

## Crate Map

Each crate has its own README with architecture and developer documentation.

- [**tcode**](tcode/) — Terminal application — server, display, edit, tree, permission clients
- [**llm-rs**](llm-rs/) — Core library — LLM provider abstraction, conversation management, tools, permissions
- [**llm-rs-macros**](llm-rs-macros/) — Proc macros for tool definitions (`#[tool]` attribute)
- [**tools**](tools/) — Built-in tool implementations (web_search, web_fetch API clients)
- [**browser-server**](browser-server/) — Headless Chrome server for web search/fetch (REST API over Unix socket or TCP)
- [**tree-sitter-tcode**](tree-sitter-tcode/) — Tree-sitter grammar for tcode conversation format
- [**lsp-client**](lsp-client/) — LSP client for code intelligence tools
- [**auth**](auth/) — OAuth authentication

## Building

Common Rust development commands:

```bash
cargo check           # Quick type checking
cargo build           # Debug build
cargo test            # Run tests
cargo fmt             # Format code
cargo clippy --all-targets  # Lint code, tests, and examples
```

Run `cargo fmt` and `cargo clippy --all-targets` after each change to ensure consistent formatting and catch common issues.

The web UI frontend is built separately with Node/Vite:

```bash
cd tcode-web/frontend
npm ci
npm run build
```

Default development builds serve `tcode-web/frontend/dist` from the checkout at runtime. For a self-contained binary that embeds the web UI, build the frontend first, then enable the bundled feature:

```bash
cargo build --features tcode/bundled-frontend
# or for a release-like local build:
cargo build --release --features tcode/bundled-frontend
```

Build the web-only container image from the repository root:

```sh
podman build -f Dockerfile-WebUI --build-arg GIT_HASH="$(git rev-parse --short HEAD)" -t localhost/tcode-remote:latest .
```

Complete the [required configuration and web-user setup](docs/08-remote.md#3-configure-tcode-and-create-a-web-user) before running the server. Run from any directory: the bind sources below are current-directory examples. Replace them with your own existing absolute directory paths, and keep those directories exclusive to this deployment.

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

Open `http://127.0.0.1:8080/`. See the [deployment guide](docs/08-remote.md#docker-web-only-deployment) for browser login through VNC, SELinux labels, and the Docker alternative.

### Development container

Install local rootless Podman before using the development container.

In the first host terminal, from the project root:
```bash
./build-dev-container.sh
./run-dev-container.sh
```

The run script runs in the foreground, initializes dependencies, and opens interactive Bash in the container. Keep this shell open; you can run development commands there.

In a second host terminal, from the project root, run tcode on the host:
```bash
tcode -c tcode-dev --container-runtime podman
```

When the foreground run stops and exits, its container is automatically removed, freeing the name. Rerun `./run-dev-container.sh`; the named volumes `tcode-dev-deps` and `tcode-dev-builds` are preserved.
The script removes stopped leftovers before starting, but never force-stops a running container.

## Releasing

Requires [`cargo-release`](https://github.com/crate-ci/cargo-release): `cargo install cargo-release`.

```sh
# Bump version in all workspace Cargo.toml files, commit, tag, and push:
cargo release 0.2.0 --execute
```

This creates a `v0.2.0` tag and pushes it. GitHub Actions then builds the web frontend, embeds it into the `tcode` binary with `--features tcode/bundled-frontend`, builds binaries for all 4 platforms, and publishes a GitHub Release (~10 minutes).

## Uninstall

```sh
# System install:
sudo rm /usr/local/bin/tcode /usr/local/bin/browser-server /usr/local/lib/libtree-sitter-tcode.*
# User install:
rm ~/.local/bin/tcode ~/.local/bin/browser-server ~/.local/lib/libtree-sitter-tcode.*
```
