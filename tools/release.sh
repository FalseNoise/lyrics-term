#!/usr/bin/env bash
# Publishes a release: tags, lets GitHub Actions build a draft, checks it,
# signs SHA256SUMS with the offline key and publishes.
#
#   tools/release.sh v2.1.0 [notes.md]
#
# Needs: gh (logged in), openssl 3, the signing key in
# ~/.local/share/lyrics-term-release/signing-key.pem (never in git).
set -euo pipefail

REPO="FalseNoise/lyrics-term"
KEY="${LYRICS_SIGNING_KEY:-$HOME/.local/share/lyrics-term-release/signing-key.pem}"

say()  { printf '\033[1m==>\033[0m %s\n' "$*"; }
die()  { printf '\033[31m==>\033[0m %s\n' "$*" >&2; exit 1; }

tag="${1:-}"
notes="${2:-}"
[ -z "$notes" ] || notes="$(realpath "$notes")"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: tools/release.sh vX.Y.Z [notes.md]"
cd "$(dirname "$0")/.."

ver="$(grep -m1 '^version = ' Cargo.toml | cut -d'"' -f2)"
[ "v$ver" = "$tag" ] || die "Cargo.toml says $ver, not ${tag#v}"
[ -f "$KEY" ] || die "signing key missing: $KEY (backup: Storage/Backups/lyrics-term/signing-key/)"
git diff --quiet && git diff --cached --quiet || die "uncommitted changes"
git fetch -q origin
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "push main first (HEAD isn't origin/main)"

# the key must be the one built into lyrics, or --update would refuse it
want="$(grep -A3 'pub const RELEASE_KEY' src/update.rs | grep -o '0x[0-9a-f][0-9a-f]' | sed 's/0x//' | tr -d '\n')"
have="$(openssl pkey -in "$KEY" -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \n')"
[ "$want" = "$have" ] || die "signing key doesn't match RELEASE_KEY in src/update.rs"

say "local selftest"
cargo build --release --locked -q
./target/release/lyrics --selftest >/dev/null || die "selftest failed"

if ! git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    git -c user.name=FalseNoise -c user.email=79712994+FalseNoise@users.noreply.github.com tag -a "$tag" -m "lyrics-term $tag"
fi
git push -q origin "$tag"

say "waiting for the build"
run=""
for _ in $(seq 1 30); do
    run="$(gh run list -R "$REPO" --workflow release.yml --branch "$tag" --limit 1 --json databaseId --jq '.[0].databaseId' 2>/dev/null || true)"
    [ -n "$run" ] && break
    sleep 5
done
[ -n "$run" ] || die "no workflow run showed up for $tag"
gh run watch -R "$REPO" "$run" --exit-status >/dev/null || die "the build failed: gh run view -R $REPO $run --log-failed"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
gh release download "$tag" -R "$REPO" -D "$work"
cd "$work"
say "checking the draft"
sha256sum -c --quiet SHA256SUMS || die "draft checksums don't match"
for b in lyrics-x86_64-linux lyrics-aarch64-linux; do
    gh attestation verify "$b" -R "$REPO" >/dev/null || die "no valid build provenance for $b"
    if grep -aq '/home/' "$b"; then die "$b contains /home/ paths"; fi
done
chmod +x lyrics-x86_64-linux lyrics-aarch64-linux
./lyrics-x86_64-linux --version | grep -qx "lyrics-term ${tag#v}" || die "x86_64 binary reports the wrong version"
./lyrics-x86_64-linux --selftest >/dev/null || die "x86_64 binary fails its selftest"

say "signing"
openssl pkeyutl -sign -inkey "$KEY" -rawin -in SHA256SUMS -out SHA256SUMS.sig
openssl pkey -in "$KEY" -pubout -out pub.pem
openssl pkeyutl -verify -pubin -inkey pub.pem -rawin -in SHA256SUMS -sigfile SHA256SUMS.sig >/dev/null || die "signature check failed"
grep ' lyrics-x86_64-linux$' SHA256SUMS > lyrics-x86_64-linux.sha256   # for 2.0-era installers
gh release upload "$tag" -R "$REPO" SHA256SUMS.sig lyrics-x86_64-linux.sha256

if [ -n "$notes" ]; then
    gh release edit "$tag" -R "$REPO" --notes-file "$notes" >/dev/null
else
    gh release edit "$tag" -R "$REPO" --notes "Install or update: \`curl -fsSL https://raw.githubusercontent.com/$REPO/main/install.sh | bash\` or \`lyrics --update\`." >/dev/null
fi
gh release edit "$tag" -R "$REPO" --draft=false --latest >/dev/null
say "published $tag: https://github.com/$REPO/releases/tag/$tag"
