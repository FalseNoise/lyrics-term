#!/usr/bin/env bash
# lyrics-term installer.
#
#   curl -fsSL https://raw.githubusercontent.com/FalseNoise/lyrics-term/main/install.sh | bash
#
# Puts the `lyrics` command in ~/.local/bin: a ready-made binary on x86_64,
# otherwise it's built from source with cargo. No sudo, no packages needed.
# Run it again to update.
#
#   bash install.sh --uninstall    remove it again (your cache too)
#   LYRICS_BUILD=1 bash install.sh build from source even on x86_64
set -euo pipefail

REPO="FalseNoise/lyrics-term"
BIN_URL="https://github.com/$REPO/releases/latest/download/lyrics-x86_64-linux"
SRC_URL="https://github.com/$REPO/archive/refs/heads/main.tar.gz"
BIN_DIR="${LYRICS_BIN_DIR:-$HOME/.local/bin}"
TARGET="$BIN_DIR/lyrics"

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33m==>\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31m==>\033[0m %s\n' "$*" >&2; exit 1; }

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$TARGET"
    rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/lyrics-term"
    say "lyrics removed"
    exit 0
fi

[ "$(uname -s)" = "Linux" ] || die "lyrics needs Linux (it follows players over MPRIS / D-Bus)"
[ "$(id -u)" -ne 0 ] || die "run this as your normal user, not root"
command -v curl >/dev/null 2>&1 || die "curl is needed"

mkdir -p "$BIN_DIR"
work="$(mktemp -d)"
tmp="$(mktemp "$BIN_DIR/.lyrics.XXXXXX")"
trap 'rm -rf "$work"; rm -f "$tmp"' EXIT

here=""
src="${BASH_SOURCE[0]:-}"
if [ -n "$src" ] && [ -f "$src" ]; then             # empty when piped from curl
    here="$(cd "$(dirname "$src")" && pwd)"
    [ -f "$here/Cargo.toml" ] || here=""
fi

download_binary() {
    [ "$(uname -m)" = "x86_64" ] || return 1
    say "downloading lyrics"
    curl -fsSL "$BIN_URL" -o "$work/lyrics" || return 1
    curl -fsSL "$BIN_URL.sha256" -o "$work/lyrics.sha256" || return 1
    local want got
    want="$(cut -d' ' -f1 < "$work/lyrics.sha256")"
    got="$(sha256sum "$work/lyrics" | cut -d' ' -f1)"
    if [ -z "$want" ] || [ "$want" != "$got" ]; then
        warn "download didn't match its checksum"
        return 1
    fi
    cp "$work/lyrics" "$tmp"
}

build_from_source() {
    if ! command -v cargo >/dev/null 2>&1; then
        warn "building needs Rust. Install it from https://rustup.rs (or your package manager), then run this again."
        return 1
    fi
    local dir="$here"
    if [ -z "$dir" ]; then
        say "downloading the source"
        curl -fsSL "$SRC_URL" | tar -xz -C "$work" || return 1
        dir="$(find "$work" -mindepth 1 -maxdepth 1 -type d | head -1)"
    fi
    say "building (takes a minute or two the first time)"
    (cd "$dir" && cargo build --release --locked) || return 1
    cp "$dir/target/release/lyrics" "$tmp"
}

if [ -n "$here" ] && command -v cargo >/dev/null 2>&1; then
    build_from_source || die "build failed"            # running from a clone
elif [ "${LYRICS_BUILD:-}" = "1" ]; then
    build_from_source || die "build failed"
else
    download_binary || build_from_source || die "couldn't download or build lyrics"
fi

chmod 755 "$tmp"
"$tmp" --version >/dev/null 2>&1 || die "the new lyrics doesn't run on this machine, not installing"
if "$tmp" --selftest >/dev/null 2>&1; then
    say "selftest passed"
else
    warn "selftest failed; after installing, run  lyrics --selftest  to see which check"
fi
mv -f "$tmp" "$TARGET"                                 # atomic swap
say "installed $("$TARGET" --version) to $TARGET"

command -v cava >/dev/null 2>&1 || warn "optional: install cava for the visualizer strip"

case ":$PATH:" in
    *":$BIN_DIR:"*) say "done! play some music and run:  lyrics" ;;
    *) warn "$BIN_DIR is not in your PATH. Add it (e.g. in ~/.bashrc):"
       warn "  export PATH=\"\$HOME/.local/bin:\$PATH\""
       say  "or run it directly:  $TARGET" ;;
esac
