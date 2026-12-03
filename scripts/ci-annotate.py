#!/usr/bin/env python3
"""Turn cargo errors and test failures in CI logs into GitHub annotations.

Job logs need a signed-in GitHub account to download, but annotations are readable through the
public check-runs API. So on failure we pack the important parts of each log into annotations.

GitHub keeps only about 4 KB of each annotation message and at most 10 annotations of each level
(error, warning, notice) per step, so the text is kept short: a warning is its first line and
its place, an error keeps a few lines of context, a failed test keeps its panic message, and a
block already shown for an earlier log (clippy repeats the warnings of check) is not repeated.
A log with nothing recognisable shows its last lines instead.

Usage: ci-annotate.py LOG [LOG...]
"""

import re
import sys

ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
LEVELS = ["error", "warning", "notice"]
PER_LEVEL = 10
PART_CHARS = 3900  # GitHub cuts an annotation message at about 4 KB
ERROR_LINES = 14
TEST_LINES = 16
TAIL_LINES = 25

DIAG = re.compile(r"^(error|warning)(\[E\d+\])?(: |:$)")
NOISE = re.compile(
    r"^(warning: `[^`]+` \(.*\) generated \d+ warnings?|warning: build failed, waiting for other jobs"
    r"|error: could not compile .*|warning: .*generated \d+ warnings?.*)"
)
PROGRESS = re.compile(
    r"^\s*(Checking|Compiling|Downloaded|Downloading|Running|Finished|Fresh|Doc-tests|Blocking)\b"
    r"|^test .* \.\.\. (ok|ignored)$|^running \d+ tests?$|^\s*$"
)


def escape(text: str) -> str:
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def compact_diag(block):
    """A compiler diagnostic: warnings as header and place, errors with some context."""
    head = block[0]
    if head.startswith("warning"):
        place = next((l.strip() for l in block[1:] if l.strip().startswith("-->")), "")
        return head + ("\n  " + place if place else "")
    return "\n".join(block[:ERROR_LINES])


def blocks_of(lines):
    out = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        if NOISE.match(line):
            i += 1
            continue
        if line.startswith("test result: FAILED") or line.startswith("error: test failed"):
            # Which crate and target failed (`error: test failed, to rerun pass -p X --lib`).
            out.append(line)
            i += 1
        elif DIAG.match(line):
            block = [line]
            i += 1
            while i < n and lines[i].strip() != "" and not DIAG.match(lines[i]):
                block.append(lines[i])
                i += 1
            out.append(compact_diag(block))
        elif line.startswith("---- "):
            # A failed test's own output: keep the panic and the assertion text.
            block = [line]
            skipping = False  # the backtrace (RUST_BACKTRACE=1) is left out
            i += 1
            while i < n and not lines[i].startswith("---- ") and not lines[i].startswith("failures:") \
                    and not lines[i].startswith("test result:"):
                if lines[i].startswith("stack backtrace:"):
                    skipping = True
                if lines[i].strip() and not skipping \
                        and not lines[i].startswith("note: run with `RUST_BACKTRACE"):
                    block.append(lines[i])
                i += 1
            out.append("\n".join(block[:TEST_LINES]))
        elif line.strip() == "failures:" and i + 1 < n and lines[i + 1].startswith("    "):
            # The list of failed test names.
            names = []
            i += 1
            while i < n and lines[i].startswith("    "):
                names.append(lines[i].strip())
                i += 1
            out.append("failed: " + ", ".join(names))
        else:
            i += 1
    return out


def main():
    # Windows runners default to cp1252; non-ASCII log text must not kill the annotations.
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    seen = set()
    text_blocks = []
    for path in sys.argv[1:]:
        try:
            with open(path, encoding="utf-8", errors="replace") as f:
                lines = ANSI.sub("", f.read()).splitlines()
        except OSError:
            continue
        if not lines:
            continue
        blocks = blocks_of(lines)
        fresh = [b for b in blocks if b not in seen]
        repeated = len({b for b in blocks if b in seen})
        seen.update(blocks)
        name = path.replace("\\", "/").rsplit("/", 1)[-1]
        header = f"== {name}: {len(set(fresh))} new, {repeated} shown before =="
        text_blocks.append(header)
        done = set()
        for b in fresh:
            if b not in done:
                done.add(b)
                text_blocks.append(b)
        # Always show the tail: a crash after some warnings prints no error block.
        tail = [l for l in lines if not PROGRESS.match(l)][-TAIL_LINES:]
        text_blocks.append("(tail)\n" + "\n".join(tail))
    # Pack whole blocks into parts of at most PART_CHARS (a longer block is cut).
    parts = []
    cur = ""
    for b in text_blocks:
        b = b[:PART_CHARS]
        if cur and len(cur) + 1 + len(b) > PART_CHARS:
            parts.append(cur)
            cur = b
        else:
            cur = f"{cur}\n{b}" if cur else b
    if cur:
        parts.append(cur)
    parts = parts[: PER_LEVEL * len(LEVELS)]
    for k, part in enumerate(parts):
        level = LEVELS[k // PER_LEVEL]
        print(f"::{level} title=ci-log part {k + 1}/{len(parts)}::{escape(part)}")


if __name__ == "__main__":
    main()
