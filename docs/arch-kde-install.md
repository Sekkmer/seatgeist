# Set up Seatgeist on Arch Linux

Start in a KDE Plasma 6 Wayland session as your normal user. For a first
install, follow [Packages](#packages), [Build binaries](#build-binaries),
[User service](#user-service), [KDE bridge](#kde-bridge) and
[Codex plugin](#codex-plugin). Stop there to try window discovery.
Capture and input are separate choices.

## Packages

For a source build on Arch, install the compiler, headers and tools.

```bash
sudo pacman -S --needed base-devel git python clang libpipewire libei libxkbcommon
```

You also need Rust and Cargo 1.96 or newer. Keep your existing toolchain if
it meets that requirement. If you have no Rust installation, use
`sudo pacman -S --needed rust`. The plugin checks use Python 3.11 or newer.

For the desktop steps, check that the KDE packaging, configuration and D-Bus
tools are installed. Plasma may have installed most of them already.

```bash
sudo pacman -S --needed kpackage kconfig qt6-tools
```

Optional packages depend on the features you choose.

- **Native KWin plugins** need CMake and matching KWin development files.
- **KWin screenshot authorization** uses `kbuildsycoca6` from `kservice`.
- **Portal features** use `xdg-desktop-portal` and `xdg-desktop-portal-kde`.
- **Screenshot tiles and clipboard commands** use `spectacle` and `wl-clipboard` respectively.

## Build binaries

Run these commands from the repository root for a **first install**. The
service expects the daemon in `~/.local/bin`. For an existing installation,
see [Safe daemon update](#safe-daemon-update) before replacing any files.

```bash
make setup-check
cargo build --workspace --release --locked
install -d "$HOME/.local/bin"
install -m 755 target/release/seatgeistd target/release/seatgeist-cli target/release/seatgeist-mcp "$HOME/.local/bin/"
export PATH="$HOME/.local/bin:$PATH"
seatgeist-cli --version
```

Keep `~/.local/bin` on the PATH of the process that starts Codex. The export
above lasts for the current shell only. If you set a custom Cargo target
directory, use its `release` directory in the install command.

## Config

You can skip configuration for window discovery. The built-in defaults allow
observation, require approval for control and deny secret fields. To customize
them, review the [configuration guide](config.md) and edit
`~/.config/seatgeist/config.toml` before starting the service.

## User service

Install and start the socket-activated user service:

```bash
mkdir -p ~/.config/systemd/user
cp systemd/seatgeistd.service systemd/seatgeistd.socket ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now seatgeistd.socket
```

Both units belong to `graphical-session.target` and run after
`graphical-session-pre.target`. This prevents an early user-manager start from
leaving the daemon without `WAYLAND_DISPLAY`, `DISPLAY`, or KDE session
metadata. `seatgeistd` consumes the inherited systemd Unix listener when
socket-activated and otherwise safely binds the configured path itself.

Until the first Seatgeist request, an active/listening socket with an inactive
daemon is expected. The KWin watcher reports this as `socket_standby` without
a startup warning. A `seatgeist-cli doctor` request starts the daemon and checks
its health; subsequent watcher checks verify live plugin registration.

The daemon uses four Tokio workers. The shipped service also sets
`MALLOC_ARENA_MAX=4`; glibc honors this to limit retained per-thread capture
allocations, while other C libraries may harmlessly ignore it.
Health reports current/peak resident memory and current resident swap. Native
window capture releases its raw KWin pipe buffer before preview encoding and
moves, rather than clones, the decoded RGBA frame into the resize path. The
unit suite exercises a 7680×4320 frame downscaled to the default 1600-pixel
preview bound.

For an installation that previously enabled the service under
`default.target`, stop that direct instance before enabling the socket:

```bash
systemctl --user disable --now seatgeistd.service
systemctl --user enable --now seatgeistd.socket
```

Check the daemon through the CLI:

```bash
seatgeist-cli doctor
seatgeist-cli capabilities
seatgeist-cli policy-status
```

The socket unit uses mode `0600` and directory mode `0700`. Keep the daemon running as the desktop user. Do not run it as root for ordinary operation.
Daemon-backed integration tests must use a private mode-`0700`
`XDG_RUNTIME_DIR` and must not inherit the live `AT_SPI_BUS_ADDRESS` or session
bus. Otherwise a test accessibility broker can replace the desktop AT-SPI
socket and make semantic tools fail until the user accessibility bus is
restarted.
The service limits starts to five per five minutes and uses stepped restart
backoff from 2 to 30 seconds, so a persistent startup fault cannot create an
unbounded one-second failure loop.

### Safe daemon update

From a development checkout, use the explicit deployment target instead of
copying and restarting the daemon by hand:

```bash
make deploy-user-daemon
```

The deployment build embeds source/build provenance, atomically replaces the
user binary, restarts only `seatgeistd.service`, and verifies that health
reports protocol version `1`, a fresh run id, a config fingerprint, and the
same executable SHA-256 as the deployed file. It does not restart KWin or the
Plasma session.

The deployment helper builds the current CLI and release daemon, refuses to
restart while a retained capture or RemoteDesktop EIS session is active,
installs a user-local KDE desktop authorization for the daemon's restricted
`org.kde.KWin.ScreenShot2` exact-window capture interface, atomically installs
the daemon at `~/.local/bin/seatgeistd`, and restarts only
`seatgeistd.service`. It waits for a successful daemon request rather than
socket existence, separately waits for the KWin bridge heartbeat, verifies
that release, installed, and running executable hashes match, and rechecks
retained-session idleness. It does not capture pixels, open a portal session,
focus a window, or send input.

## KDE Update Readiness

For native-plugin installations, keep the non-blocking compatibility and
session-readiness monitor enabled. See the [native plugin monitoring and
recovery runbook](human-input-activity.md) for monitoring-only installation,
read-only checks, and safe recovery after KDE updates. Matching installed
plugin versions do not prove they are loaded in the current session. The
monitor diagnoses this separately and does not automatically rebuild code,
restart the compositor, or broaden input permissions.

## Panic-Stop Shortcut

Install the panic-stop helper somewhere KDE's global shortcut runner can execute:

```bash
install -Dm755 scripts/seatgeist-panic-stop-hotkey ~/.local/bin/seatgeist-panic-stop-hotkey
```

Bind `~/.local/bin/seatgeist-panic-stop-hotkey` to a KDE custom shortcut if you want a keyboard emergency stop. With no arguments it runs `seatgeist-cli panic-stop enable`, so the request still goes through the daemon and is journaled. If KDE's shortcut environment cannot find the CLI, set `SEATGEIST_CLI=/home/$USER/.cargo/bin/seatgeist-cli` in the shortcut command or wrap it in a small shell command.

Verify the binding target manually before assigning a shortcut:

```bash
~/.local/bin/seatgeist-panic-stop-hotkey
seatgeist-cli panic-stop status
seatgeist-cli panic-stop disable
```

## KDE bridge

The KWin bridge is an explicit KDE configuration mutation. Install it only from the target KDE session:

```bash
make install-kwin-script
seatgeist-cli kwin-bridge-status
```

The install target updates the user-local package and enabled flag, then
reloads only the Seatgeist script when the KWin scripting service is live. If
it reports that loading was deferred, log into the target KDE session and run
the target again, or let the enabled script load at the next session start.

Private host-bus test daemons must pass `--disable-kwin-bridge` (or set
`SEATGEIST_DISABLE_KWIN_BRIDGE=1`) so they cannot publish the production
well-known name. Nested KDE fixtures instead use their own session bus and may
exercise the bridge normally.

Before the script publishes its first active-window update, active-window reads can report the documented bridge-not-yet-reporting state. The script republishes its current snapshot every two seconds, so a daemon-only restart should recover without focusing a window. If it remains empty, update/reload the installed script with `make install-kwin-script`, then re-check status.

For an already-installed integration, use the narrow reload targets:

```bash
make reload-kwin-bridge
make reload-kwin-activity
make reload-kwin-agent-seat
```

The binary-plugin targets compare the embedded plugin factory ABI with the
running KWin version before calling KWin's `/Plugins` API. The helper verifies
the component after loading and refuses a compositor restart request. The
agent-seat target only loads an absent plugin; it refuses to unload a live
one, even with no active captures. Removing published `wl_seat` globals caused
fatal `wl_fixes` protocol errors in connected clients on KWin 6.7.4. Use a
normal logout/login after saving work to activate native agent-seat updates.
Once the v2 seat host is loaded, compatible Rust action-planner changes use
`make deploy-user-daemon` without logout: native seats/client bindings stay
alive, while retained capture sessions must be closed and reopened around the
guarded daemon restart. Independent MCP clients must each release their own
sessions; the deployment helper checks global session activity. If the
ABI differs, rebuild and use a normal logout/login; never replace
`plasma-kwin_wayland` in place on a DRM session.

### KDE Connect recovery after KWin restarts

KDE Connect receives remote mouse and keyboard packets through a
portal-mediated RemoteDesktop/EIS session owned by KWin. A `kdeconnectd`
process that survives a compositor restart can retain a dead session and stop
processing device traffic. Install the user-scoped recovery integration with:

```bash
make install-kdeconnect-kwin-recovery-user
```

The installer routes KDE Connect D-Bus activation into its generated,
systemd-managed autostart unit, orders that unit after KWin and the KDE portal,
and installs an asynchronous KWin `ExecStartPost` hook. After a future KWin
start, the hook restarts only an already-active KDE Connect service and asks it
to refresh network links. Initial login does not start KDE Connect early, and
the installer never restarts KWin.

Installation restarts the existing `kdeconnectd` once so it moves out of an
unmanaged transient D-Bus scope. Existing pairing and the KDE portal's stored
remote-desktop permission are preserved. Remove the integration with:

```bash
make uninstall-kdeconnect-kwin-recovery-user
```

## Backend Diagnostics

Run safe read-only diagnostics before enabling control:

```bash
seatgeist-cli capture-backends
seatgeist-cli input status
seatgeist-cli input uinput-status
seatgeist-cli input pointer-calibration
seatgeist-cli atspi tree --focused
```

The matching safe smoke targets are:

```bash
make smoke
make validate-install-assets
make validate-traces
make smoke-trace-replay
make smoke-mcp
make smoke-capture-backends
make smoke-uinput-status
make smoke-pointer-calibration
```

When `--output` is omitted for direct CLI `screenshot`, `screenshot-tile`, or `wait-for-change` commands, Seatgeist writes a timestamped PNG under `$XDG_RUNTIME_DIR/seatgeist/screenshots/`, using the same `/run/user/<uid>` fallback as the daemon socket defaults if `XDG_RUNTIME_DIR` is missing.

`make smoke-monitors`, `make smoke-windows`, `make smoke-clipboard`, and `make smoke-atspi` require a real KDE user session and may observe session state. `make gui-eval-portal-screenshot` validates live portal Screenshot capture when the portal interface is visible, first through the default noninteractive request and then through `--portal-interactive` if the portal cancels; it may show a desktop consent dialog, and `SEATGEIST_PORTAL_SCREENSHOT_STRICT=1` makes cancellation fail instead of skip. `make gui-eval-remote-desktop-probe` validates the live RemoteDesktop consent path when the interface and active-window guard metadata are visible; set `SEATGEIST_REMOTE_DESKTOP_STRICT=1` to require a started session instead of accepting a cancelled/ended probe. `make gui-eval-remote-desktop-eis-session` validates the retained RemoteDesktop EIS session lifecycle and minimal explicit-backend input attempts; it may show a portal dialog and can send one minimal scroll plus one minimal `Shift` key-combo only after method approval, an active-window guard, and EIS readiness checks pass. Set `SEATGEIST_REMOTE_DESKTOP_EIS_STRICT=1` to require the stored session to start, and set `SEATGEIST_REMOTE_DESKTOP_EIS_INPUT_STRICT=1` to require both minimal input attempts to succeed. `seatgeist-cli input remote-desktop-probe` is an explicit policy-gated RemoteDesktop consent-path probe that may show a portal dialog and closes the transient session without sending input. `seatgeist-cli input remote-desktop-eis-probe` uses the same consent path, calls `ConnectToEIS`, reports compact libei runtime state, immediately closes the returned FD, and still sends no input. `make smoke-gui-input` sends real keyboard and pointer input into a disposable KWrite/Kate document and should only be run intentionally. `make gui-eval-kcalc-visual` sends real keyboard input into KCalc through method-scoped approvals and writes a KCalc active-window screenshot artifact when Spectacle is available. `make gui-eval-firefox-localhost-button` launches Firefox with a disposable profile against a temporary localhost page, clicks a guarded window-local test button, verifies the local server received the click, and writes a Firefox active-window screenshot artifact when Spectacle is available.

For release-blocking live evidence, use `SEATGEIST_RELEASE_LIVE_EVALS_APPROVED=1 make release-live-evals`. It refuses to run without the explicit environment variable, enables strict portal/RemoteDesktop modes, runs the KWrite/Kate, KCalc, Firefox localhost, portal Screenshot, RemoteDesktop probe, and retained EIS session evals, then checks that `make release-readiness` reports `live_eval_evidence` as complete.

## Portal Screenshot v3 Targets

Use the read-only v3 diagnostic before assuming an Arch/KDE package upgrade will make `--portal-target` work:

```bash
make portal-screenshot-v3-status
seatgeist-cli capture-backends
```

The diagnostic does not install packages, run `pacman -Syu`, call `aur-step`, restart services, request portal consent, or capture pixels. It reports the user-session `org.freedesktop.portal.Screenshot` `version`, the optional `AvailableTargets` bitmask, installed Arch package versions for the KDE/portal screenshot path, visible pending upgrades from the local pacman sync database, and whether `aur-step` is present.

The upstream xdg-desktop-portal frontend and backend documentation describes the Screenshot interface version 3 and states that `AvailableTargets` plus the `target` option were added in version 3. Seatgeist therefore treats missing `AvailableTargets` or a reported Screenshot version below 3 as a hard reason to reject `--portal-target` requests instead of silently falling back to a different capture shape. If the diagnostic still reports Screenshot v2 after normal system updates and a user-session restart, prefer Seatgeist's bounded full-screen/tile capture path or a future documented KWin-native fallback rather than weakening the policy check.

## Optional Uinput

Use uinput only when the local operator accepts a privileged virtual-input fallback. Install the packaged udev rule and add the user to the narrow `uinput` group as documented in `docs/uinput-setup.md`, then log out and back in before retrying:

```bash
seatgeist-cli input uinput-status
seatgeist-cli input status
```

All keyboard and pointer actions still flow through daemon policy, panic-stop, active-window guards when supplied, and the journal.

## Codex plugin

Follow the [local plugin instructions](plugin.md#local-marketplace-install)
from this checkout with the same user and PATH that will launch Codex.
Run `make check-local-codex-install` and open a fresh Codex session.
Ask it to list application names without reading window contents or sending
input. Review the Stop audit hook through Codex before trusting it.

## Exact window capture

A standard Codex install can take screenshots through Seatgeist. Skip
this step if all you need is window discovery or accessibility.

First check for an existing grant. If one exists, review
[what changing it does](mcp-tools.md#revocable-local-capture-permission)
before continuing.

```bash
python3 scripts/local-capture-permission.py status
```

On a fresh install, the first command below lets the daemon use KWin's
screenshot interface. The second approves the installed MCP server for
individual windows. **Any client running that binary under your account**
can request screenshots of policy-allowed windows, including covered ones.
This does not grant whole-display capture or permission to send input.

```bash
scripts/install-kwin-screenshot-authorization.py
python3 scripts/local-capture-permission.py enable --allow-exact-windows
seatgeist-cli capture-backends
```

The default binary is `~/.local/bin/seatgeist-mcp`. If you installed it
elsewhere, pass its absolute path with `--mcp-binary`. After upgrading the
binary, review it, run the enable command again and start a fresh Codex
session. The old approval only covers the previous build.

To check the whole path, open a blank editor and ask Codex to find that
window, open a Seatgeist window session, show one preview and close the
session without sending input or closing the editor.

To stop further capture, run this at any time.

```bash
python3 scripts/local-capture-permission.py revoke
```

## Approval Flow

The daemon must be configured to read the [approval file](config.md) before
the following grants have any effect. Choose only the method you need.
Each example grants access for one minute.

```bash
seatgeist-cli approve --safety-class control-semantic --method focus_window --ttl-ms 60000
seatgeist-cli approve --safety-class control-semantic --method move_window --ttl-ms 60000
seatgeist-cli approve --safety-class control-semantic --method launch_window --ttl-ms 60000
seatgeist-cli approve --safety-class control-semantic --method resize_window --ttl-ms 60000
seatgeist-cli approve --safety-class control-keyboard --method page_zoom --ttl-ms 60000
```

Control actions should include active-window guards when possible. Full-resolution screenshots, clipboard reads, destructive actions, and secret-looking text fields remain separately gated.

## Troubleshooting

Use journal filters to distinguish policy denials from backend failures:

```bash
seatgeist-cli journal tail --limit 20
seatgeist-cli journal tail --method focus_window --ok false
```

Health and journal output include run/build correlation. Structured errors
also include `reason_code`; for example, a KeePassXC target is
`kind=app_denied reason=protected_application`, which is a terminal policy
decision rather than a signal to try another backend.

If capture fails, check `seatgeist-cli capture-backends` first. If input fails, check `seatgeist-cli input status` and `seatgeist-cli input uinput-status` before changing udev, groups, or services.
