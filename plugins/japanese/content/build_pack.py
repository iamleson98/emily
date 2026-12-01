"""Build the Japanese tutor content pack (N5+N4, English meanings) from Nihongo Path's public API.

Run from the repo root: python3 plugins/japanese/content/build_pack.py plugins/japanese/content/pack.json
"""
import json, subprocess, sys
BASE = "https://japanese-liart.vercel.app/api"
def get(path):
    out = subprocess.run(["curl", "-sfL", "--max-time", "60", f"{BASE}/{path}"], check=True, capture_output=True)
    return json.loads(out.stdout)
def keep(d, keys):
    return {k: d[k] for k in keys if d.get(k) not in (None, "", [])}
vocab = []
for lvl in ("N5", "N4"):
    for v in get(f"vocabulary?level={lvl}")["items"]:
        vocab.append(keep(v, ["word", "reading", "romaji", "meaning", "level", "lesson",
                              "category", "pos", "verbGroup", "exampleJp", "exampleEn", "order"]))
g = get("grammar")
g = g.get("items", g) if isinstance(g, dict) else g
grammar = []
for x in g:
    if x.get("level") not in ("N5", "N4"):
        continue
    ex = []
    try:
        ex = [keep(e, ["jp", "en"]) for e in json.loads(x.get("examples") or "[]")][:3]
    except Exception:
        pass
    item = keep(x, ["title", "level", "lesson", "structure", "meaning", "order"])
    if ex: item["examples"] = ex
    grammar.append(item)
kana = [keep(x, ["char", "romaji", "type", "row", "order"]) for r in get("kana")["rows"] for x in r["items"]]
pack = {"source": "Nihongo Path (japanese-liart.vercel.app)", "vocab": vocab, "grammar": grammar, "kana": kana}
json.dump(pack, open(sys.argv[1], "w"), ensure_ascii=False, separators=(",", ":"))
print(f"vocab {len(vocab)}, grammar {len(grammar)}, kana {len(kana)}", file=sys.stderr)
