#!/usr/bin/env bash
# Report source build prerequisites without starting a service or contacting KWin.
set -eu
cd "$(dirname "$0")/.."
minimum=$(sed -n 's/^rust-version = "\([^"]*\)"/\1/p' Cargo.toml)
: "${minimum:?Cannot read workspace rust-version from Cargo.toml}"
failed=0
missing() {
    printf 'Missing  %s\n' "$1"
    failed=1
}

for tool in rustc cargo; do
    if version=$("$tool" --version 2>/dev/null); then
        version=${version#* }
        version=${version%% *}
        if [[ $(printf '%s\n' "$minimum" "$version" | sort -V | head -1) != "$minimum" ]]; then
            missing "$tool $minimum or newer (found $version)"
        fi
    else
        missing "$tool $minimum or newer"
    fi
done

command -v cc >/dev/null || missing "C compiler and linker (base-devel on Arch)"
if command -v pkg-config >/dev/null; then
    for module in 'libpipewire-0.3 >= 1.0' libspa-0.2 libei-1.0 xkbcommon; do
        pkg-config --exists "$module" || missing "$module development files"
    done
else
    missing "pkg-config (pkgconf on Arch) to locate native libraries"
fi

if (( failed )); then
    echo "See docs/arch-kde-install.md for build packages, then rerun make setup-check."
else
    echo "Found Rust, Cargo, cc and native library metadata. The build also needs libclang for bindgen."
    echo "Try make smoke to check the daemon and CLI without installing them."
fi

echo
echo "Desktop extras (optional for the build)"
if [[ ${XDG_SESSION_TYPE:-} != wayland || -z ${WAYLAND_DISPLAY:-} || ${XDG_CURRENT_DESKTOP:-} != *KDE* ]]; then
    echo "  Run desktop setup inside a KDE Plasma 6 Wayland session."
fi
for tool in systemctl kpackagetool6 kwriteconfig6 qdbus6 codex; do
    if ! command -v "$tool" >/dev/null; then
        echo "  $tool is missing from PATH."
    fi
done
if ! command -v seatgeist-mcp >/dev/null; then
    echo "  After installation, check that Codex can find seatgeist-mcp on PATH."
fi
echo "  For window screenshots, approve the local MCP server (docs/arch-kde-install.md)."
exit "$failed"
