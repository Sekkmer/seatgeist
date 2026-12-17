# Seatgeist Codex Plugin

The repository ships a local Codex plugin bundle under `plugin/`.

## Contents

- `plugin/.codex-plugin/plugin.json`: plugin metadata, skill path, and MCP config path.
- `plugin/.mcp.json`: bounded core-profile stdio MCP server entry for
  `seatgeist-mcp --stdio --tool-profile core`.
- `plugin/skills/`: Seatgeist operating workflows for computer use, GUI testing, browser debugging, and desktop triage.
- `plugin/hooks/hooks.json`: Codex `Stop` hook config for writing a compact local audit summary.
- `plugin/hooks/seatgeist_audit_summary.py`: fail-open audit hook that writes `target/seatgeist-hook-audit/latest.json` with git status, recent Seatgeist journal metadata, failure counts, unguarded-control counts, method/safety-class/client tool counts with process/pid fallback, compact active-window context, and opt-in artifact metadata when present.

## Local marketplace install

First [install the binaries](arch-kde-install.md#build-binaries), start the
[user socket](arch-kde-install.md#user-service) and check that
`seatgeist-cli doctor` reports `ok`. Run the following in the repository
root, from the shell you use to launch Codex. Keep the checkout in place
because the marketplace points to it.

```bash
seatgeist-mcp --version
codex plugin marketplace add .
codex plugin list --marketplace seatgeist-local --available
codex plugin add seatgeist@seatgeist-local --json
make check-local-codex-install
```

Look for `local-codex-install: ok`. Start a new Codex session. The plugin
starts `seatgeist-mcp --stdio --tool-profile core` using Codex's PATH.
The server uses the default daemon socket unless `SEATGEIST_SOCKET` is set.
Window discovery works without a retained capture grant. Review
[the additional requirements for capture](arch-kde-install.md#exact-window-capture)
before trying to open a window session.

## Isolated installation test

For a repeatable noninteractive install smoke that does not mutate your real Codex config, run:

```bash
make smoke-codex-plugin-install
```

For a real installed-plugin skill-discovery smoke, start a fresh Codex exec session in read-only mode and explicitly invoke one bundled skill:

```bash
codex exec --sandbox read-only -C "$PWD" 'Use $seatgeist-desktop-triage. Do not run shell commands and do not control the desktop. If the skill is available, answer exactly one line beginning SKILL_OK followed by the skill name and one safety rule from the skill. If it is unavailable, answer exactly SKILL_MISSING.'
```

This confirms Codex can discover the installed skill without exercising desktop control. Live MCP tool tests still require a running `seatgeistd` socket and should start with read-only tools such as readiness, safety status, observation, and journal tail before any input action.

To check the real local Codex install after moving or renaming a checkout, run:

```bash
make check-local-codex-install
```

This reads `$CODEX_HOME` or `~/.codex`, verifies that the `seatgeist-local` marketplace source points at the current checkout, validates and hashes the installed plugin cache against the complete source plugin tree, and checks that `seatgeist-mcp`, `seatgeist-cli`, and `seatgeistd` resolve and are not stale links to an old checkout path.

### For maintainers refreshing an edited plugin

Development reinstalls use the version currently declared in
`plugin/.codex-plugin/plugin.json`, including a Codex cachebuster suffix. The
installed-cache check follows that version instead of assuming `0.1.0`, and the
Stop hook resolves any cachebuster directory rather than embedding one version.
`make refresh-local-codex-plugin` uses the Codex plugin-creator cachebuster
helper (an optional maintainer tool, unnecessary for first install), runs `codex plugin add seatgeist@seatgeist-local --json`, and requires
the strict tree hash to match. Start a new Codex thread afterward so the updated
skills and MCP contract are loaded.

## Validation

Run the repo-local plugin validator:

```bash
make validate-plugin
```

The normal project gate also runs this validator:

```bash
make verify
```

The validator checks manifest metadata, relative plugin paths, MCP server config, skill frontmatter, the required four skill names, the bundled Stop audit hook, and the hook's compact audit aggregation behavior.

`make check-local-codex-install` is intentionally separate from `make verify` because it inspects the operator's personal Codex config, installed plugin tree, and `PATH`, not only repository files.

## Hook Trust

Codex loads plugin-bundled hooks through the normal hook trust flow. Review and trust the Seatgeist hook with `/hooks` before expecting it to run. The hook does not consume prompt text or hook stdin; it writes only repo status, HEAD, and compact Seatgeist journal metadata plus aggregate audit counts under `target/seatgeist-hook-audit/latest.json`. Client counts prefer explicit journal `client.tool` values such as `seatgeist-mcp` and fall back to peer process name or pid for older entries. If the daemon is configured to journal artifact metadata, the hook preserves the compact artifact kind, path, byte count, and SHA-256 fields from recent examples.

## Local Use Examples

Open Kate or KWrite and type into a disposable file:

```text
Use Seatgeist to open a disposable KWrite document, type hello, save it, and report the journal summary.
```

Verify a localhost web UI in Firefox:

```text
Use Seatgeist only if Playwright cannot see the current logged-in Firefox session. Observe the Firefox window, focus it with guards, navigate to localhost, and confirm the visible result.
```

Reproduce a GUI bug and turn it into a test:

```text
Use Seatgeist GUI testing to reproduce this KDE app bug, collect bounded screenshot evidence, then add a deterministic regression test.
```
