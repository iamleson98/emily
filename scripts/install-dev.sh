#!/usr/bin/env bash
# Build Emily in release mode, sign it with a stable identity, and install it to ~/.local/bin.
#
# A stable signature matters on macOS: Keychain "Always Allow" and the microphone permission
# are tied to the code signature, so re-signing every build with the same identity means you
# approve once instead of after every rebuild.
#
# Identity: $EMILY_SIGN_ID (a name or SHA-1 fingerprint), else the first "Apple Development"
# identity in your keychain, else ad-hoc (works, but macOS will re-prompt after each build).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest="${EMILY_INSTALL_DIR:-$HOME/.local/bin}"
target="${CARGO_TARGET_DIR:-$root/target}"

id="${EMILY_SIGN_ID:-}"
if [[ -z "$id" ]]; then
  id="$(security find-identity -v -p codesigning 2>/dev/null \
        | awk '/Apple Development/ { print $2; exit }')"
fi

mkdir -p "$target/release/deps"   # sherpa-rs build script expects it to exist
(cd "$root" && cargo build --release -p emily)

tmp="$dest/.emily.new"
mkdir -p "$dest"
cp "$target/release/emily" "$tmp"
if [[ -n "$id" ]]; then
  codesign --force --sign "$id" --identifier dev.emily.agent --timestamp=none "$tmp"
  echo "signed with a stable identity"
else
  codesign --force --sign - --identifier dev.emily.agent "$tmp"
  echo "warning: no signing identity found; signed ad-hoc (expect permission prompts after rebuilds)" >&2
fi
mv -f "$tmp" "$dest/emily"   # atomic replace: a running Emily keeps its old copy
echo "installed $dest/emily"
