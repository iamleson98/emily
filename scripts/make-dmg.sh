#!/usr/bin/env bash
# Package dist/Emily.app into dist/Emily-<version>-macos-<arch>.dmg (compressed UDZO).
#
# Usage: scripts/make-dmg.sh [--app PATH] [--out DIR]
#
#   --app PATH   the Emily.app to package (default: <repo>/dist/Emily.app; build it with
#                scripts/bundle.sh)
#   --out DIR    where the .dmg goes (default: the folder of the app)
#
# The disk image holds Emily.app and an "Applications" shortcut to drag it onto.
# Arch is the machine's (arm64 or x86_64); override with EMILY_DMG_ARCH.
#
# Signing and notarizing are OFF (no certificate yet). To switch them on later, set:
#   EMILY_SIGN_ID            "Developer ID Application: ..." identity: bundle.sh then signs the
#                            app with it, and this script signs the .dmg too
#   EMILY_NOTARY_PROFILE     a `xcrun notarytool store-credentials` profile name: this script
#                            then submits the .dmg, waits, and staples the ticket
# With neither set, the DMG is unsigned and users open it once with right-click > Open.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
app="$root/dist/Emily.app"
out=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --app) [[ $# -ge 2 ]] || { echo "--app needs a path" >&2; exit 2; }; app="$2"; shift ;;
        --out) [[ $# -ge 2 ]] || { echo "--out needs a directory" >&2; exit 2; }; out="$2"; shift ;;
        -h | --help) sed -n '2,19p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
    shift
done

[[ -d "$app" ]] || { echo "error: $app not found; run scripts/bundle.sh first" >&2; exit 1; }
out="${out:-$(dirname "$app")}"
mkdir -p "$out"

version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app/Contents/Info.plist")"
arch="${EMILY_DMG_ARCH:-$(uname -m)}"
dmg="$out/Emily-$version-macos-$arch.dmg"

stage="$(mktemp -d "${TMPDIR:-/tmp}/emily-dmg.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
echo "==> staging $app"
ditto "$app" "$stage/Emily.app" # keeps the signature, symlinks and attributes
ln -s /Applications "$stage/Applications"

echo "==> creating $dmg"
rm -f "$dmg"
hdiutil create -volname "Emily" -srcfolder "$stage" -fs HFS+ -format UDZO -imagekey zlib-level=9 \
    -ov "$dmg" > /dev/null

if [[ -n "${EMILY_SIGN_ID:-}" && "${EMILY_SIGN_ID}" != "-" ]]; then
    echo "==> signing the disk image"
    codesign --force --sign "$EMILY_SIGN_ID" --timestamp "$dmg"
fi
if [[ -n "${EMILY_NOTARY_PROFILE:-}" ]]; then
    echo "==> notarizing (this waits for Apple)"
    xcrun notarytool submit "$dmg" --keychain-profile "$EMILY_NOTARY_PROFILE" --wait
    xcrun stapler staple "$dmg"
fi

hdiutil verify "$dmg" > /dev/null
echo "Built: $dmg ($(du -h "$dmg" | awk '{print $1}'))"
