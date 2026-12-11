# Browser Setup

## Why a Browser?

tcode uses headless Chrome for its `web_search` and `web_fetch` tools. Unlike API-based search services, this means the browser uses **your own accounts and logins** — you get your Kagi results, access to sites behind your logins, and the same browsing context you would have in a normal browser. Web-only sessions rely on this same browser setup.

A shared `browser-server` process manages the Chrome instance, tab pooling, and lifecycle. Multiple tcode sessions share the same browser-server.

## Chrome/Chromium Setup

Install Chrome or Chromium on the machine that runs `tcode browser` or
`browser-server`; neither command installs it automatically.

If several browsers are installed, select one explicitly with `CHROME`:

```bash
CHROME=/usr/bin/chromium tcode browser
# For a snap installation, use its actual launcher instead:
# CHROME=/snap/bin/chromium tcode browser
```

Set `CHROME` to the full path of an existing browser executable, without
arguments. Use the same setting for `tcode browser` and your tcode sessions,
and restart any running browser-server after changing it.

**Ubuntu/Debian:**

On Ubuntu 24.04 and later, `apt install chromium-browser` redirects to the
snap package, which works with tcode. The browser profile path differs for
snap packages (see [Profile location](#profile-location) below).

```bash
sudo apt install chromium-browser
```

To install a non-snap Chromium via PPA:

```bash
sudo add-apt-repository ppa:xtradeb/apps -y
sudo apt update
sudo apt install chromium
```

Alternatively, install Google Chrome from <https://www.google.com/chrome/>.

**macOS:**

```bash
brew install --cask google-chrome
```

Or download from the website.

## First-Time Browser Setup

Run `tcode browser` to launch Chrome with a persistent profile. Use this
window to log in to your accounts:

- Log in to **Kagi** to use it as your search engine
- Log in to **GitHub**, **Google**, or any other service you want the agent
  to access
- Google search technically works without authentication, but a fresh
  profile will usually hit Google's CAPTCHA / "unusual traffic" page on
  the first queries and searches will fail. Before using `web_search`
  against Google, either log in to your Google account in this window, or
  run a few manual Google searches here to warm the profile up. Cookies
  persist and are reused by the headless browser-server.

### Profile location

tcode automatically selects the profile directory based on your Chrome
installation. Interactive and headless modes create this directory if it is
missing and reuse the same profile:

| Chrome package        | Profile path                                  |
|-----------------------|-----------------------------------------------|
| system (deb, PPA)    | `~/.tcode/chrome/`                            |
| Google Chrome (deb)  | `~/.tcode/chrome/`                            |
| Snap (chromium)      | `~/snap/chromium/common/.tcode-chrome/`       |
| Snap (google-chrome) | `~/snap/google-chrome/common/.tcode-chrome/`  |

Cookies, sessions, and all browser storage are saved in this persistent
profile and reused by the headless browser-server. You only need to log
in once — your sessions carry over across tcode restarts. Run this setup
before using web-only sessions if you need logged-in search or page
access.

Chrome keeps lock files in the profile while a browser uses the profile. tcode
classifies this lock at each launch. It removes a stale lock by itself and
prints a warning, so no manual file deletion is necessary. A live Chromium
process that uses the profile stops the launch with an error that names the
owner PID:

```text
Chrome profile is locked by a live Chromium process (pid <pid>, profile <path>). Stop that process, then retry.
```

Never run two browser processes on the same profile at the same time.

The headless browser closes gracefully. After 60 s without an open tab it
asks Chrome to close and waits up to 5 s for the process to exit. It does
the same when the browser-server exits and before it restarts after a failed
tab. A clean exit removes the lock files from the profile.

`tcode browser` requests shutdown of the default local browser-server before
it opens a visible browser window. It then waits up to 10 s for the profile
to become free. Stop a browser-server that uses a custom `--socket` path
manually, for example with `pkill -f browser-server`. Stop any other browser
processes using this profile and avoid using other tcode sessions during
setup. When finished, close the browser window and press Ctrl+C in the
terminal.

If the profile stays locked, the command reports:

```text
The browser-server did not release the Chrome profile within 10s. If a browser-server runs on a custom --socket path, stop it manually (for example: pkill -f browser-server). Lock file: <path>
```

### Container profile copies

For `tcode remote` in a container, you can create a profile with
[VNC mode](#vnc-mode). To reuse a host profile, stop the host browser and any
other process using it, then copy the complete profile directory to a separate,
writable location. Mount only this dedicated copy in the container; never
share the original or a live profile between browsers. See the
[container deployment guide](08-remote.md#docker-web-only-deployment)
for build, copy, and run commands.

## VNC mode

On Linux, VNC mode opens Chromium on a virtual display. Use the noVNC page
in your web browser to set up logins, including inside a container. Install
Chrome or Chromium as described above. On Debian or Ubuntu, also install:

```sh
sudo apt install xvfb openbox x11vnc websockify novnc xfonts-base
```

Start the session:

```sh
tcode browser --vnc
```

Open the printed URL:

```text
http://127.0.0.1:6080/vnc.html?autoconnect=true&resize=scale&path=websockify
```

The default listener is `127.0.0.1:6080`. Use `--vnc-port` to select another
port, `--vnc-bind-host` to select an IPv4 bind address, and `--vnc-size` to
set the screen and window size (default `1440x900`). See the
[command reference](03-commands.md#tcode-browser) for limits and defaults.

The noVNC page has no authentication. Anyone who can reach it can control
the browser and its logged-in accounts. Keep access on loopback or use a
user-managed tunnel. A non-loopback `--vnc-bind-host` prints a warning.
The internal VNC server listens only on loopback, and the virtual X display
does not listen on TCP.

VNC mode creates a missing profile directory and reuses the
[same persistent profile](#profile-location) as normal `tcode browser`,
`web_search`, `web_fetch`, and the web UI. It stops the default local
browser-server before it opens Chromium. Stop any other browser-server or
browser that uses this profile. Avoid web tool calls while VNC mode is
active; they cannot use the locked profile.

When setup is complete, press Ctrl+C in the terminal that runs
`tcode browser --vnc`. Chromium closes and saves the profile before the VNC
session stops. Wait for the saved-session message and command exit. The next
web tool call can restart the local browser-server and use the saved logins.
If shutdown reports an error, profile changes may not be saved.

For container build, port, and start commands, see the
[container deployment guide](08-remote.md#docker-web-only-deployment).
VNC mode starts only when you run `tcode browser --vnc`.

## Browser Server Configuration

By default, tcode auto-manages a local browser-server via Unix socket at `~/.tcode/browser-server.sock`. Multiple tcode sessions share one server, and it exits after 5 minutes of inactivity.

For a remote browser-server, set in your config file:

```toml
browser_server_url = "http://host:8090"
browser_server_token = "your-bearer-token"
```

See [02-configuration.md](02-configuration.md#browser-server-config) for more details.
