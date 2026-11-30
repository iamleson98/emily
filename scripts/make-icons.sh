#!/usr/bin/env bash
# Regenerate the committed icon files from the icon that is drawn in code:
#   assets/Emily.icns   (macOS app bundle; needs iconutil, so run it on a Mac)
#   assets/emily.ico    (Windows exe and installer; PNG-compressed, 16-256 px)
#
# Usage: scripts/make-icons.sh [path-to-emily-binary]   (default: target/release/emily)
# Run it again only when the drawing in app/src/app_icon.rs changes, and commit the results.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bin="${1:-${CARGO_TARGET_DIR:-$root/target}/release/emily}"
[[ -x "$bin" ]] || { echo "error: $bin not found; build first or pass the binary" >&2; exit 1; }
work="$(mktemp -d "${TMPDIR:-/tmp}/emily-icons.XXXXXX")"
trap 'rm -rf "$work"' EXIT
mkdir -p "$root/assets"
"$bin" icon-set "$work/Emily.iconset" > /dev/null
iconutil -c icns "$work/Emily.iconset" -o "$root/assets/Emily.icns"
python3 -I - "$work/Emily.iconset" "$root/assets/emily.ico" << 'PY'
import os
import struct
import sys

src, out = sys.argv[1], sys.argv[2]
files = [(16, "icon_16x16.png"), (32, "icon_32x32.png"), (64, "icon_32x32@2x.png"),
         (128, "icon_128x128.png"), (256, "icon_256x256.png")]
pngs = []
for size, name in files:
    with open(os.path.join(src, name), "rb") as f:
        pngs.append((size, f.read()))
head = struct.pack("<HHH", 0, 1, len(pngs))
offset = 6 + 16 * len(pngs)
entries = b""
body = b""
for size, png in pngs:
    dim = 0 if size >= 256 else size  # 0 means 256 in an ICO directory
    entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(png), offset + len(body))
    body += png
with open(out, "wb") as f:
    f.write(head + entries + body)
PY
echo "wrote assets/Emily.icns and assets/emily.ico"
