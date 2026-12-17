# Seatgeist

[![Checks](https://github.com/Sekkmer/seatgeist/actions/workflows/checks.yml/badge.svg?branch=master)](https://github.com/Sekkmer/seatgeist/actions/workflows/checks.yml)

Seatgeist lets Codex work with apps on your **KDE Plasma 6 Wayland** desktop.
It can list windows, read the controls an app exposes through accessibility,
and, with permission, interact with a specific window.

Once connected, try asking Codex for a read-only check.

> Use Seatgeist to find my text editor. Tell me which tabs you can see.
> Leave the keyboard, mouse and clipboard alone.

With the optional KWin plugins, an agent can use its own keyboard and
pointer in a compatible Wayland window while you keep typing in another.

**Experimental, built from source.** Arch Linux is the main development
environment. A standard Codex install can read window information and
accessibility data. Repeated screenshots of a specific window and independent
input require a client managed by the AOF agent supervisor.
[How capture permissions work](docs/mcp-tools.md#revocable-local-capture-permission)

## Try it before you install

You’ll need Linux, Git, Make, Rust 1.96 or newer and the
[build dependencies](docs/arch-kde-install.md#packages).

```bash
git clone https://github.com/Sekkmer/seatgeist.git
cd seatgeist
make setup-check
make smoke
```

`make setup-check` checks your tools and libraries. Missing desktop extras
are fine for this test. `make smoke` builds the daemon
and CLI, starts a temporary service on a private socket, prints diagnostics
and stops it. Look for `"type": "health"` and `"status": "ok"`. The KWin
bridge is off during this test, so some desktop features will show as
unavailable. The test sends no input and installs no services.

## Connect your desktop

Follow the [Arch Linux setup guide](docs/arch-kde-install.md) in your
Plasma session. Start with the first two steps. Add the rest as needed.

| I want to… | What to set up | How to check it |
| --- | --- | --- |
| Start Seatgeist on demand | [User service and socket](docs/arch-kde-install.md#user-service) | `seatgeist-cli doctor` |
| List windows and inspect accessible controls | [KWin script bridge](docs/arch-kde-install.md#kde-bridge) | `seatgeist-cli windows` |
| Ask Codex to use Seatgeist | [Local Codex plugin](docs/plugin.md#local-marketplace-install) | `make check-local-codex-install` |
| Inspect an exact window, even when covered | [KWin screenshot access and an approved client](docs/arch-kde-install.md#exact-window-capture) | `seatgeist-cli capture-backends` |
| Use a separate pointer and keyboard | [Activity and agent-seat plugins](docs/agent-seat.md#build-and-install) | `seatgeist-cli input status` |

Only install the native plugins if you need them. They depend on the exact
KWin version and need rebuilding after KWin upgrades. After
`make install-kwin-agent-seat-user`, save your work and log out and back in
normally. Never unload the running seat plugin or restart KWin in place.
Independent input requires native Wayland and an app that supports multiple
seats. XWayland windows cannot use this feature.

## What can an agent do?

The daemon runs as your desktop user. It checks each action against your
[policy](docs/config.md) and records it in a local journal. By default,
control requires approval and secret fields are denied. A `prompt` decision
blocks the action until a matching grant exists. No approval dialog pops up.

Window titles, accessible text and screenshots can contain private information.
Only connect clients you trust. Review the [safety guide](docs/safety.md)
and [emergency stop](docs/arch-kde-install.md#panic-stop-shortcut) before
enabling input.

## Something missing?

- **No windows?** Run `seatgeist-cli kwin-bridge-status` from your Plasma session.
- **No Codex tools?** Check that `seatgeist-mcp --version` works in the shell
  that launches Codex, then start a fresh session.
- **A request failed?** Run `seatgeist-cli readiness` and
  `seatgeist-cli journal tail --limit 10`. Check the reason before retrying.
  An app can receive input even if confirmation times out.

## Contributing

Run `cargo fmt --all`, `cargo test --workspace --locked` and
`cargo check --workspace --locked`. The broader `make verify` target also
needs KDE development tools and runs desktop diagnostics.

[Architecture](docs/architecture.md) · [MCP tools](docs/mcp-tools.md) ·
[Supported environments and limits](docs/unsupported-paths.md)

Licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your option.
