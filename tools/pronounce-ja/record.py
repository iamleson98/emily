#!/usr/bin/env python3
"""Record the Phase 0 pronunciation test set (run it yourself in Terminal; about 15 minutes).

For each line it shows the Japanese, the romaji and what to do, plays an example, then
records you: press Enter to start, Enter again to stop. Takes are saved as 16 kHz mono WAV in
~/Library/Application Support/emily/tutor-test/ (private, never committed). Run it again to
continue where you stopped; finished lines are skipped.

    python3 tools/pronounce-ja/record.py            # all lines
    python3 tools/pronounce-ja/record.py e05 w11    # redo just these
"""
import os
import pathlib
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
OUT = pathlib.Path.home() / "Library/Application Support/emily/tutor-test"


def load_items():
    items = []
    for line in (HERE / "testset.psv").read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        id_, kind, ref, err, text, kana, romaji, accent, how = line.split("|")
        items.append(dict(id=id_, kind=kind, ref=ref, err=err, text=text, kana=kana,
                          romaji=romaji, accent=accent, how=how))
    return items


REF = pathlib.Path.home() / "Library/Caches/emily-phase0/vv_no7"


def say(item_id, kana):
    """Play the VOICEVOX No.7 example (rendered in Phase 0); fall back to the Mac voice."""
    ref = REF / f"{item_id}.wav"
    if ref.exists():
        subprocess.run(["afplay", str(ref)], check=False)
    else:
        subprocess.run(["say", "-v", "Kyoko", "-r", "150", kana], check=False)


def record(path):
    tmp = path.with_suffix(".part.wav")
    proc = subprocess.Popen(
        ["ffmpeg", "-loglevel", "error", "-f", "avfoundation", "-i", ":default",
         "-ac", "1", "-ar", "16000", "-y", str(tmp)],
        stdin=subprocess.PIPE)
    input("   ● recording... press Enter when you finish ")
    try:
        proc.communicate(b"q", timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
    if proc.returncode not in (0, 255) or not tmp.exists() or tmp.stat().st_size < 8000:
        print("   (nothing was recorded: is the microphone allowed for Terminal in"
              " System Settings > Privacy & Security > Microphone?)")
        tmp.unlink(missing_ok=True)
        return False
    tmp.replace(path)
    return True


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    items = load_items()
    wanted = set(sys.argv[1:])
    todo = [i for i in items if (i["id"] in wanted if wanted else
                                 not (OUT / f"{i['id']}.wav").exists())]
    print(f"{len(todo)} line(s) to record. Speak at your normal volume, about 30 cm from the mic.")
    print("Keys: Enter = record, p = play again, s = skip, q = quit.\n")
    for n, it in enumerate(todo, 1):
        path = OUT / f"{it['id']}.wav"
        wrong = it["kind"] == "err"
        print(f"[{n}/{len(todo)}] {it['id']}  {'❌ SAY IT WRONG ON PURPOSE' if wrong else '✅ say it correctly'}")
        print(f"   {it['text']}")
        print(f"   say: {it['romaji']}   ({it['kana']})")
        if it["how"]:
            print(f"   how: {it['how']}")
        play = True
        while True:
            if play:
                say(it["id"], it["kana"])
                play = False
            cmd = input("   Enter = record, p = play, s = skip, q = quit > ").strip().lower()
            if cmd == "q":
                return
            if cmd == "s":
                break
            if cmd == "p":
                play = True
                continue
            if record(path):
                again = input("   saved. l = listen, r = redo, Enter = next > ").strip().lower()
                if again == "l":
                    subprocess.run(["afplay", str(path)], check=False)
                    again = input("   r = redo, Enter = next > ").strip().lower()
                if again == "r":
                    continue
                break
        print()
    print(f"Done. Takes are in {OUT}")


if __name__ == "__main__":
    try:
        main()
    except (KeyboardInterrupt, EOFError):
        print("\nStopped. Run again to continue.")
