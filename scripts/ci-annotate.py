#!/usr/bin/env python3
"""Turn cargo errors and test failures in CI logs into GitHub annotations.

Job logs need a signed-in GitHub account to download, but annotations are readable through the
public check-runs API. So on failure we pack the important parts of each log (compiler error
blocks, test failure sections and the log's tail) into at most 10 error annotations.

Usage: ci-annotate.py LOG [LOG...]
"""

import re
import sys

ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
MAX_ANNOTATIONS = 10
MAX_CHARS = 60000  # GitHub keeps up to 64 KB of annotation message


def escape(text: str) -> str:
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def interesting(lines):
    out = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        if re.match(r"^(error|warning)(\[E\d+\])?(: |:$)", line) or line.startswith("failures:") \
                or "panicked at" in line or line.startswith("---- "):
            block = [line]
            i += 1
            while i < n and lines[i].strip() != "" and not re.match(r"^(error|warning)(\[E\d+\])?:", lines[i]):
                block.append(lines[i])
                i += 1
            out.append("\n".join(block[:80]))
        else:
            i += 1
    return out


def main():
    chunks = []
    for path in sys.argv[1:]:
        try:
            with open(path, encoding="utf-8", errors="replace") as f:
                lines = ANSI.sub("", f.read()).splitlines()
        except OSError:
            continue
        blocks = interesting(lines)
        # De-duplicate identical blocks (the same error for several targets).
        seen = set()
        uniq = []
        for b in blocks:
            if b not in seen:
                seen.add(b)
                uniq.append(b)
        body = f"== {path}: {len(uniq)} blocks ==\n" + "\n\n".join(uniq)
        body += "\n\n== tail ==\n" + "\n".join(lines[-60:])
        chunks.append(body)
    text = "\n\n".join(chunks)
    parts = [text[i:i + MAX_CHARS] for i in range(0, len(text), MAX_CHARS)][:MAX_ANNOTATIONS]
    for k, part in enumerate(parts, 1):
        print(f"::error title=ci-log part {k}/{len(parts)}::{escape(part)}")


if __name__ == "__main__":
    main()
