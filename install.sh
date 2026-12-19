#!/usr/bin/env bash
# lyrics-term installer.
#
#   curl -fsSL https://raw.githubusercontent.com/FalseNoise/lyrics-term/main/install.sh | bash
#
# Installs what lyrics needs with your package manager (asks for sudo once),
# then puts the `lyrics` command in ~/.local/bin. Run it again to update.
#
#   bash install.sh --uninstall    remove it again (your cache too)
#   LYRICS_NO_DEPS=1 bash install.sh   skip the package step
set -euo pipefail

REPO_RAW="https://raw.githubusercontent.com/FalseNoise/lyrics-term/main"
BIN_DIR="${LYRICS_BIN_DIR:-$HOME/.local/bin}"
TARGET="$BIN_DIR/lyrics"

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33m==>\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31m==>\033[0m %s\n' "$*" >&2; exit 1; }

if [ "${1:-}" = "--uninstall" ]; then
    rm -f "$TARGET"
    rm -rf "${XDG_CACHE_HOME:-$HOME/.cache}/lyrics-term"
    say "lyrics removed (system packages were left installed)"
    exit 0
fi

[ "$(uname -s)" = "Linux" ] || die "lyrics needs Linux (it follows players over MPRIS / D-Bus)"
[ "$(id -u)" -ne 0 ] || die "run this as your normal user, not root (it asks for sudo itself)"

SUDO=""
if [ "${LYRICS_NO_DEPS:-}" != "1" ]; then
    command -v sudo >/dev/null 2>&1 && SUDO="sudo"
fi

# pkg_install <required packages...> -- <optional packages...>
# Required ones go in one go; optional ones one at a time so a missing
# package on some distro release doesn't stop the rest.
pkg_install() {
    local req=() opt=() seen_sep=0 p
    for p in "$@"; do
        if [ "$p" = "--" ]; then seen_sep=1; continue; fi
        if [ $seen_sep = 0 ]; then req+=("$p"); else opt+=("$p"); fi
    done
    say "installing: ${req[*]}"
    "${INSTALL[@]}" "${req[@]}" || die "could not install the required packages above"
    for p in "${opt[@]}"; do
        "${INSTALL[@]}" "$p" >/dev/null 2>&1 && say "optional: $p ok" || warn "optional: $p not available, skipped"
    done
}

install_deps() {
    if [ "${LYRICS_NO_DEPS:-}" = "1" ]; then say "skipping packages (LYRICS_NO_DEPS=1)"; return; fi
    if command -v pacman >/dev/null 2>&1; then
        INSTALL=($SUDO pacman -S --needed --noconfirm)
        pkg_install python python-gobject playerctl -- python-numpy python-pillow cava ffmpeg fontconfig inter-font
    elif command -v apt-get >/dev/null 2>&1; then
        $SUDO apt-get update -qq || true
        INSTALL=($SUDO apt-get install -y -qq)
        pkg_install python3 python3-gi gir1.2-playerctl-2.0 playerctl -- python3-numpy python3-pil cava ffmpeg fontconfig fonts-inter
    elif command -v dnf >/dev/null 2>&1; then
        INSTALL=($SUDO dnf install -y -q)
        pkg_install python3 python3-gobject playerctl -- python3-numpy python3-pillow cava ffmpeg-free fontconfig rsms-inter-fonts
    elif command -v zypper >/dev/null 2>&1; then
        INSTALL=($SUDO zypper --non-interactive install)
        pkg_install python3 python3-gobject playerctl typelib-1_0-Playerctl-2_0 -- python3-numpy python3-Pillow cava ffmpeg fontconfig google-inter-fonts
    else
        warn "unknown package manager. Install these yourself, then run this again with LYRICS_NO_DEPS=1:"
        warn "  python3, PyGObject, playerctl (with its GObject typelib)"
        warn "  optional: numpy + pillow (big lyrics), cava (visualizer), ffmpeg (embedded lyrics), Inter font"
        exit 1
    fi
}

install_deps

mkdir -p "$BIN_DIR"
here=""
src="${BASH_SOURCE[0]:-}"
if [ -n "$src" ] && [ -f "$src" ]; then             # empty when piped from curl
    here="$(cd "$(dirname "$src")" && pwd)"
fi
tmp="$(mktemp "$BIN_DIR/.lyrics.XXXXXX")"
trap 'rm -f "$tmp"' EXIT
if [ -n "$here" ] && [ -f "$here/lyrics" ] && [ "${LYRICS_FROM_WEB:-}" != "1" ]; then
    cp "$here/lyrics" "$tmp"                      # running from a clone
else
    say "downloading lyrics"
    curl -fsSL "$REPO_RAW/lyrics" -o "$tmp" || die "download failed"
fi
head -1 "$tmp" | grep -q python3 || die "downloaded file doesn't look right, not installing"
chmod 755 "$tmp"
mv -f "$tmp" "$TARGET"
trap - EXIT

# Check it can actually run.
if python3 -c 'import gi; gi.require_version("Playerctl", "2.0"); from gi.repository import Playerctl' 2>/dev/null; then
    say "playerctl bindings ok"
else
    warn "python can't load Playerctl yet; lyrics won't start until PyGObject + playerctl are installed"
fi
if python3 "$TARGET" --selftest >/dev/null 2>&1; then
    say "selftest passed"
else
    warn "selftest failed; run  lyrics --selftest  to see which check"
fi
python3 -c 'import numpy, PIL' 2>/dev/null || warn "no numpy/pillow: works, but without the big bouncy line"
command -v cava >/dev/null 2>&1 || warn "no cava: works, but without the visualizer"

say "installed to $TARGET"
case ":$PATH:" in
    *":$BIN_DIR:"*) say "done! play some music and run:  lyrics" ;;
    *) warn "$BIN_DIR is not in your PATH. Add it (e.g. in ~/.bashrc):"
       warn "  export PATH=\"\$HOME/.local/bin:\$PATH\""
       say  "or run it directly:  $TARGET" ;;
esac
