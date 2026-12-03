"""Build the kana table (`kana.json`) from Nihongo Path's public API.

The tutor teaches only the kana from a table; every word, kanji and grammar point is written by
the model. Run from the repo root: python3 plugins/japanese/content/build_kana.py plugins/japanese/content/kana.json
"""
import json, subprocess, sys

BASE = "https://japanese-liart.vercel.app/api"


def get(path):
    out = subprocess.run(["curl", "-sfL", "--max-time", "60", f"{BASE}/{path}"], check=True, capture_output=True)
    return json.loads(out.stdout)


kana = [
    {"char": k["char"], "romaji": k["romaji"], "type": k["type"], "row": k["row"]}
    for row in get("kana")["rows"]
    for k in row["items"]
]
json.dump(kana, open(sys.argv[1], "w"), ensure_ascii=False, separators=(",", ":"))
print(f"kana {len(kana)}", file=sys.stderr)
