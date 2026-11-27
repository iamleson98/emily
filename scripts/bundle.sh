#!/usr/bin/env bash
# Build Javis.app: a menu-bar app bundle around the release binary.
#
# Usage: scripts/bundle.sh [--skip-build] [--out DIR]
#
#   --skip-build   use the existing release binary instead of running cargo
#   --out DIR      put Javis.app in DIR (default: <repo>/dist)
#
# Honors CARGO_TARGET_DIR. The binary links whisper.cpp and sherpa-onnx statically, so there
# are no dylibs to copy. Started with no arguments the bundle's binary behaves like `javis run`,
# so double-clicking Javis.app just works.
#
# The app icon is drawn by the binary itself (`javis icon-set`) and packed with iconutil.
#
# Signing identity: $JAVIS_SIGN_ID (a name or SHA-1 fingerprint; "-" forces ad-hoc), else the
# first "Apple Development" identity in your keychain, else ad-hoc. A stable identity matters:
# the microphone permission and Keychain "Always Allow" are tied to the code signature, so with
# the same identity you approve once instead of after every rebuild (same logic as
# scripts/install-dev.sh).
set -euo pipefail

BUNDLE_ID="dev.javis.agent"
APP_NAME="Javis"
MIN_MACOS="13.0"
MIC_REASON="Javis listens for “Hey Javis” and to your requests. Audio stays on this Mac."

skip_build=0
out_dir=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --skip-build) skip_build=1 ;;
        --out)
            [[ $# -ge 2 ]] || { echo "--out needs a directory" >&2; exit 2; }
            out_dir="$2"
            shift
            ;;
        -h | --help)
            sed -n '2,19p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target_dir="${CARGO_TARGET_DIR:-$root/target}"
binary="$target_dir/release/javis"
dist="${out_dir:-$root/dist}"
app="$dist/$APP_NAME.app"

if [[ "$skip_build" -eq 0 ]]; then
    echo "==> cargo build --release -p javis"
    mkdir -p "$target_dir/release/deps" # the sherpa-rs build script expects it to exist
    (cd "$root" && cargo build --release -p javis)
fi

if [[ ! -x "$binary" ]]; then
    echo "error: $binary not found; run without --skip-build" >&2
    exit 1
fi

# "javis 0.1.0" -> "0.1.0"
version="$("$binary" --version | awk '{print $2}')"
version="${version:-0.1.0}"

work="$(mktemp -d "${TMPDIR:-/tmp}/javis-bundle.XXXXXX")"
trap 'rm -rf "$work"' EXIT

echo "==> assembling $app (version $version)"
mkdir -p "$dist"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/javis"
chmod 755 "$app/Contents/MacOS/javis"
# The VieNeu-TTS sidecar script, found next to the binary at Contents/Resources/.
cp "$root/scripts/vieneu_server.py" "$app/Contents/Resources/vieneu_server.py"

echo "==> drawing the app icon"
icon_key=""
if "$binary" icon-set "$work/$APP_NAME.iconset" > /dev/null 2>&1 \
    && iconutil -c icns "$work/$APP_NAME.iconset" -o "$app/Contents/Resources/$APP_NAME.icns"; then
    icon_key="    <key>CFBundleIconFile</key>
    <string>$APP_NAME</string>"
else
    echo "warning: could not build the app icon; the bundle will use the generic one" >&2
fi

cat > "$app/Contents/Info.plist" << PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleExecutable</key>
    <string>javis</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleVersion</key>
    <string>$version</string>
$icon_key
    <key>LSMinimumSystemVersion</key>
    <string>$MIN_MACOS</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.productivity</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSMicrophoneUsageDescription</key>
    <string>$MIC_REASON</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
PLIST
printf 'APPL????' > "$app/Contents/PkgInfo"

if command -v plutil > /dev/null 2>&1; then
    plutil -lint "$app/Contents/Info.plist" > /dev/null
fi

id="${JAVIS_SIGN_ID:-}"
if [[ -z "$id" ]]; then
    id="$(security find-identity -v -p codesigning 2> /dev/null \
        | awk '/Apple Development/ { print $2; exit }')"
fi
if [[ -n "$id" && "$id" != "-" ]]; then
    echo "==> signing with identity $id"
    sign=(codesign --force --sign "$id" --identifier "$BUNDLE_ID" --timestamp=none)
    signed="a stable identity"
else
    echo "==> signing ad-hoc (set JAVIS_SIGN_ID, or install an Apple Development certificate,"
    echo "    to avoid permission prompts after every rebuild)"
    sign=(codesign --force --sign - --identifier "$BUNDLE_ID")
    signed="an ad-hoc signature"
fi
"${sign[@]}" "$app/Contents/MacOS/javis"
"${sign[@]}" "$app"
codesign --verify --strict --verbose=1 "$app"

cat << DONE

Built: $app (signed with $signed)

Install it and start it at every login:
    javis install --bundle "$app"
or by hand:
    cp -R "$app" /Applications/ && open /Applications/$APP_NAME.app

macOS asks for microphone access the first time it listens.
DONE
