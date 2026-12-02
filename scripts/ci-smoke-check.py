#!/usr/bin/env python3
"""Check the report of `emily run --smoke` in CI.

Prints the report as a notice annotation (readable without signing in), one error annotation
per failed check, and exits 1 if anything failed.

Usage: ci-smoke-check.py REPORT.json EXIT_CODE [LOG]

With LOG, the run's output must not contain "already borrowed" (gpui could not handle a
message because a system call reached it inside an update) or "panicked".
"""

import json
import sys


def main() -> int:
    path, code = sys.argv[1], int(sys.argv[2])
    log = ""
    if len(sys.argv) > 3:
        with open(sys.argv[3], encoding="utf-8", errors="replace") as f:
            log = f.read()
    try:
        with open(path, encoding="utf-8") as f:
            report = json.load(f)
    except (OSError, ValueError) as e:
        print(f"::error title=smoke::no report ({e}); exit code {code}")
        return 1
    text = json.dumps(report, separators=(",", ":"))
    print(f"::notice title=smoke report (exit {code})::{text}")

    overlay = report.get("overlay", {})
    first = overlay.get("first") or {}
    hidden = overlay.get("hidden") or {}
    reshown = overlay.get("reshown") or {}
    hotkey = report.get("hotkey", {})
    checks = {
        "exit code 0": code == 0,
        "finished": report.get("finished") is True,
        "not timed out": report.get("timed_out") is False,
        "tray icon": report.get("tray", {}).get("ok") is True,
        # Another program holding the key is noted as skipped, not failed.
        "hotkey registered (or taken by another program)": hotkey.get("ok") is True
        or bool(hotkey.get("skipped")),
        "Settings opened": report.get("settings_opened", {}).get("ok") is True,
        "Settings closed": report.get("settings_closed", {}).get("ok") is True,
        "alive after the last window closed": report.get("alive_after_last_window_closed")
        is True,
        "no window left after Settings closed": report.get("windows_after_close") == 0,
        "overlay window created": overlay.get("created") is True,
        "overlay styles (topmost, tool window, layered, no-activate, click-through)": first.get(
            "style_ok"
        )
        is True,
        "overlay visible": first.get("visible") is True,
        "overlay did not take the keyboard": first.get("foreground") is False,
        "overlay click-through switches off and on": overlay.get("passthrough_toggles") is True,
        "overlay hidden after the conversation": hidden.get("visible") is False,
        "overlay shown again": reshown.get("visible") is True,
        "overlay styles kept when shown again": reshown.get("style_ok") is True,
        "overlay did not take the keyboard when shown again": reshown.get("foreground") is False,
        'no "already borrowed" in the output': "already borrowed" not in log,
        'no "panicked" in the output': "panicked" not in log,
    }
    failed = [name for name, ok in checks.items() if not ok]
    for name in failed:
        print(f"::error title=smoke::{name} failed")
    for item in report.get("skipped", []):
        print(f"::warning title=smoke skipped::{item}")
    print(f"{len(checks) - len(failed)}/{len(checks)} smoke checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
