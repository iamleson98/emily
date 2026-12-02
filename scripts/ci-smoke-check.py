#!/usr/bin/env python3
"""Check the report of `emily run --smoke` in CI.

Prints the report as a notice annotation (readable without signing in), one error annotation
per failed check, and exits 1 if anything failed.

Usage: ci-smoke-check.py REPORT.json EXIT_CODE
"""

import json
import sys


def main() -> int:
    path, code = sys.argv[1], int(sys.argv[2])
    try:
        with open(path, encoding="utf-8") as f:
            report = json.load(f)
    except (OSError, ValueError) as e:
        print(f"::error title=smoke::no report ({e}); exit code {code}")
        return 1
    text = json.dumps(report, separators=(",", ":"))
    print(f"::notice title=smoke report (exit {code})::{text}")

    overlay = report.get("overlay", {})
    checks = {
        "exit code 0": code == 0,
        "finished": report.get("finished") is True,
        "not timed out": report.get("timed_out") is False,
        "tray icon": report.get("tray", {}).get("ok") is True,
        "hotkey registered": report.get("hotkey", {}).get("ok") is True,
        "Settings opened": report.get("settings_opened", {}).get("ok") is True,
        "Settings closed": report.get("settings_closed", {}).get("ok") is True,
        "alive after the last window closed": report.get("alive_after_last_window_closed")
        is True,
        "no window left after Settings closed": report.get("windows_after_close") == 0,
        "overlay shown": overlay.get("shown") is True,
        "overlay styles (topmost, tool window, layered, no-activate, click-through)": overlay.get(
            "style_ok"
        )
        is True,
        "overlay click-through switches off and on": overlay.get("passthrough_toggles") is True,
        "overlay visible": overlay.get("visible") is True,
        "overlay did not take the keyboard": overlay.get("foreground") is False,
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
