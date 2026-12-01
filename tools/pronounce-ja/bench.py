"""Phase 0 bench: can a small CTC model score Japanese pronunciation against a known target?

Prototype only (Python, never shipped). Run with the Phase 0 venv:

    ~/Library/Caches/emily-phase0/venv/bin/python -I tools/pronounce-ja/bench.py \
        --audio ~/Library/Caches/emily-phase0/kyoko --models base,reazon [--verbose]

For every take it force-aligns the target kana, decodes what the model heard, and flags moras
as missing / wrong / extra / too short / too long; single words also get a pitch-accent check.
It then reports, per error type, how many deliberate mistakes were caught and how many correct
takes raised a false alarm.
"""
import argparse
import json
import pathlib
import time

import numpy as np
import soundfile as sf

HERE = pathlib.Path(__file__).resolve().parent
MODELS_DIR = pathlib.Path.home() / "Library/Caches/emily-phase0/models"

SMALL = set("ゃゅょぁぃぅぇぉゎ")
HIRA = [chr(c) for c in range(ord("ぁ"), ord("ゖ") + 1)] + ["ー"]
VOWEL_ROWS = {
    "a": "あかさたなはまやらわがざだばぱぁゃ",
    "i": "いきしちにひみりぎじぢびぴぃ",
    "u": "うくすつぬふむゆるぐずづぶぷぅゅ",
    "e": "えけせてねへめれげぜでべぺぇ",
    "o": "おこそとのほもよろをごぞどぼぽぉょ",
}
VOWEL_OF = {ch: v for v, chars in VOWEL_ROWS.items() for ch in chars}
VOWEL_KANA = {"a": "あ", "i": "い", "u": "う", "e": "え", "o": "お"}


# ---------------------------------------------------------------- text

def to_hira(s):
    out = []
    for ch in s:
        o = ord(ch)
        out.append(chr(o - 0x60) if 0x30A1 <= o <= 0x30F6 else ch)
    return "".join(c for c in out if c in HIRA)


def moras(kana):
    """Split kana into moras; returns list of (start_char, end_char)."""
    spans = []
    for i, ch in enumerate(kana):
        if ch in SMALL and spans:
            spans[-1] = (spans[-1][0], i + 1)
        else:
            spans.append((i, i + 1))
    return spans


def equivalents(kana, j):
    """Spellings the model may use for the sound at kana[j] (orthography vs pronunciation)."""
    ch = kana[j]
    prev = kana[j - 1] if j else ""
    alt = {ch}
    alt |= {"わ": {"は"}, "え": {"へ"}, "お": {"を"}, "ず": {"づ"}, "じ": {"ぢ"}}.get(ch, set())
    pv = VOWEL_OF.get(prev)
    if ch == "ー" and pv:
        alt.add(VOWEL_KANA[pv])
    if pv and VOWEL_OF.get(ch) == pv and ch in "あいうえお":
        alt.add("ー")
    if pv == "o" and ch in "うお":
        alt |= {"う", "お", "ー"}
    if pv == "e" and ch in "いえ":
        alt |= {"い", "え", "ー"}
    return alt


def long_kind(kana, j):
    """'geminate' for っ, 'long' for a lengthened vowel, 'n' for ん, else None."""
    ch = kana[j]
    if ch == "っ":
        return "geminate"
    if ch == "ん":
        return "n"
    if ch == "ー":
        return "long"
    pv = VOWEL_OF.get(kana[j - 1]) if j else None
    if ch in "あいうえお" and pv and (VOWEL_OF.get(ch) == pv or (pv == "o" and ch == "う")
                                     or (pv == "e" and ch == "い")):
        return "long"
    return None


# ---------------------------------------------------------------- models

class Model:
    """Frame log-probabilities (softmax over the model's whole vocabulary) for blank + hiragana."""

    def __init__(self, name):
        self.name = name
        if name in ("reazon", "large8"):
            import onnxruntime as ort
            d = MODELS_DIR / ("aligner-ja" if name == "reazon" else
                              "wav2vec2-large-xlsr-japanese-hiragana")
            opts = ort.SessionOptions()
            opts.intra_op_num_threads = 6
            self.sess = ort.InferenceSession(str(d / "model.int8.onnx"), opts)
            vocab = json.loads((d / "vocab.json").read_text())
            blank = 0 if name == "reazon" else json.loads((d / "config.json").read_text())["pad_token_id"]
        else:
            import torch
            from transformers import Wav2Vec2ForCTC
            d = MODELS_DIR / {"base": "wav2vec2-base-japanese-asr",
                              "large": "wav2vec2-large-xlsr-japanese-hiragana"}[name]
            torch.set_num_threads(6)
            self.torch = torch
            self.net = Wav2Vec2ForCTC.from_pretrained(str(d)).eval()
            vocab = json.loads((d / "vocab.json").read_text())
            blank = self.net.config.pad_token_id
        self.alphabet = ["<b>"] + [c for c in HIRA if c in vocab]
        self.ids = np.array([blank] + [vocab[c] for c in self.alphabet[1:]])
        self.index = {c: i for i, c in enumerate(self.alphabet)}

    def logprobs(self, wav):
        x = (wav - wav.mean()) / (wav.std() + 1e-7)
        if self.name in ("reazon", "large8"):
            logits = self.sess.run(None, {"input_values": x[None].astype(np.float32)})[0][0]
        else:
            with self.torch.inference_mode():
                logits = self.net(self.torch.from_numpy(x[None].astype(np.float32))).logits[0].numpy()
        # Renormalise over blank + kana: Reazon spends most of its mass on kanji tokens, which
        # says nothing about which kana was pronounced. (A no-op for the hiragana-only models.)
        sub = logits[:, self.ids].astype(np.float64)
        sub -= sub.max(axis=1, keepdims=True)
        return sub - np.log(np.exp(sub).sum(axis=1, keepdims=True))


# ---------------------------------------------------------------- alignment

def emissions(lp, model, kana):
    """lp restricted to each target position's equivalent set (max over spellings)."""
    cols = []
    for j in range(len(kana)):
        ids = [model.index[c] for c in equivalents(kana, j) if c in model.index]
        cols.append(lp[:, ids].max(axis=1) if ids else np.full(len(lp), -30.0))
    return np.stack(cols, axis=1)


def viterbi(lp, em, kana):
    """CTC Viterbi over blank-interleaved states (vectorised over states).
    Returns (best log score, per-token first frame, per-token last frame)."""
    T, N = len(lp), len(kana)
    S = 2 * N + 1
    neg = -1e18
    emit = np.empty((T, S))
    emit[:, 0::2] = lp[:, :1]
    if N:
        emit[:, 1::2] = em
    skip = np.zeros(S, dtype=bool)
    for s in range(3, S, 2):
        skip[s] = kana[(s - 1) // 2] != kana[(s - 3) // 2]
    dp = np.full(S, neg)
    dp[0] = emit[0, 0]
    if N:
        dp[1] = emit[0, 1]
    bp = np.zeros((T, S), dtype=np.int8)
    for t in range(1, T):
        stay = dp
        step = np.concatenate(([neg], dp[:-1]))
        jump = np.where(skip, np.concatenate(([neg, neg], dp[:-2])), neg)
        cand = np.stack([stay, step, jump])
        arg = cand.argmax(axis=0)
        dp = cand[arg, np.arange(S)] + emit[t]
        bp[t] = arg
    s = S - 1 if N == 0 or dp[S - 1] >= dp[S - 2] else S - 2
    score = dp[s]
    first, last = [None] * N, [None] * N
    for t in range(T - 1, -1, -1):
        if s % 2 == 1:
            j = (s - 1) // 2
            last[j] = t if last[j] is None else last[j]
            first[j] = t
        s -= bp[t, s]
    return float(score), first, last


def greedy(lp, model):
    best = lp.argmax(axis=1)
    out, prev = [], 0
    for b in best:
        if b != prev and b != 0:
            out.append(model.alphabet[b])
        prev = b
    return "".join(out)


def diff_ops(target, heard):
    """Levenshtein alignment where equivalent spellings match for free.
    Returns per-target-char op ('ok','sub:<c>','del') and insertions keyed by target index."""
    n, m = len(target), len(heard)
    eq = [equivalents(target, j) for j in range(n)]
    D = np.zeros((n + 1, m + 1))
    D[:, 0] = np.arange(n + 1)
    D[0, :] = np.arange(m + 1)
    for i in range(1, n + 1):
        for k in range(1, m + 1):
            c = 0 if heard[k - 1] in eq[i - 1] else 1
            D[i, k] = min(D[i - 1, k - 1] + c, D[i - 1, k] + 1, D[i, k - 1] + 1)
    ops, ins = ["ok"] * n, {}
    i, k = n, m
    while i or k:
        if i and k and D[i, k] == D[i - 1, k - 1] + (0 if heard[k - 1] in eq[i - 1] else 1):
            if heard[k - 1] not in eq[i - 1]:
                ops[i - 1] = "sub:" + heard[k - 1]
            i, k = i - 1, k - 1
        elif i and D[i, k] == D[i - 1, k] + 1:
            ops[i - 1] = "del"
            i -= 1
        else:
            ins.setdefault(max(i - 1, 0), []).append(heard[k - 1])
            k -= 1
    return ops, ins


VOICED = dict(zip("かきくけこさしすせそたちつてとはひふへほ", "がぎぐげござじずぜぞだぢづでどばびぶべぼ"))
VOICED.update({v: k for k, v in list(VOICED.items())})
CONFUSE = {
    "つ": ["す", "ちゅ", "ず"], "ず": ["じゅ", "ぞ"], "づ": ["じゅ", "ぞ"], "ざ": ["じゃ"],
    "ぜ": ["じぇ"], "ぞ": ["じょ"], "ひ": ["し"], "し": ["ひ"], "ふ": ["ほ", "ぷ"],
    "ら": ["だ", "な"], "り": ["ぢ", "に"], "る": ["づ", "ぬ"], "れ": ["で", "ね"], "ろ": ["ど", "の"],
}
NEEDS_PAUSE_ROWS = set("かきくけこさしすせそたちつてとぱぴぷぺぽ")


def variants(kana):
    """Likely learner mistakes: (variant kana, target mora index, message)."""
    out = []
    spans = moras(kana)
    for mi, (a, b) in enumerate(spans):
        m = kana[a:b]
        kind = long_kind(kana, a)
        def put(rep, msg, at=(a, b)):
            out.append((kana[:at[0]] + rep + kana[at[1]:], mi, msg))
        if kind == "geminate":
            put("", "missing small っ (short pause)")
        elif kind == "long":
            put("", "vowel too short (make it long)")
        elif kind == "n":
            put("", "missing ん")
        else:
            head, tail = m[0], m[1:]
            for c in CONFUSE.get(head, []) + ([VOICED[head]] if head in VOICED else []):
                put(c + tail, f"said {c + tail} instead of {m}")
            if tail in ("ゃ", "ゅ", "ょ"):
                put(head + "やゆよ"["ゃゅょ".index(tail)], f"split {m} into two sounds")
                put(head, f"said {head} instead of {m}")
            v = VOWEL_OF.get(m[-1])
            if v and b < len(kana) and kana[b] in NEEDS_PAUSE_ROWS:
                put(m + "っ", "extra small っ pause", (a, b))
            if v and (b >= len(kana) or long_kind(kana, b) is None):
                put(m + VOWEL_KANA[v], "vowel too long", (a, b))
    return out


# ---------------------------------------------------------------- pitch

def f0_track(wav, sr=16000, hop=160, win=640, fmin=70, fmax=420, thresh=0.15):
    """Plain YIN. Returns f0 per 10 ms frame (0 = unvoiced)."""
    taus = np.arange(int(sr / fmax), int(sr / fmin) + 1)
    f0 = []
    for start in range(0, len(wav) - win - taus[-1], hop):
        x = wav[start:start + win + taus[-1]]
        frame = x[:win]
        if np.sqrt((frame ** 2).mean()) < 0.01:
            f0.append(0.0)
            continue
        d = np.array([((frame - x[t:t + win]) ** 2).sum() for t in range(1, taus[-1] + 1)])
        cmnd = d * np.arange(1, len(d) + 1) / np.maximum(np.cumsum(d), 1e-12)
        cand = cmnd[taus[0] - 1:]
        below = np.where(cand < thresh)[0]
        if not len(below):
            f0.append(0.0)
            continue
        i = below[0]
        while i + 1 < len(cand) and cand[i + 1] < cand[i]:
            i += 1
        f0.append(sr / (taus[0] + i))
    return np.array(f0)


def accent_pattern(n, a):
    if a == 0:
        return [0] + [1] * (n - 1)
    if a == 1:
        return [1] + [0] * (n - 1)
    return [0] + [1 if i < a else 0 for i in range(1, n)]


def accent_score(wav, mora_frames, accent):
    """Correlation between per-mora pitch (semitones) and the expected high/low pattern."""
    f0 = f0_track(wav)
    vals, pat = [], accent_pattern(len(mora_frames), accent)
    for (a, b), p in zip(mora_frames, pat):
        seg = f0[a * 2:b * 2]  # CTC frames are 20 ms, pitch frames 10 ms
        seg = seg[seg > 0]
        if len(seg):
            vals.append((12 * np.log2(np.median(seg)), p))
    if len(vals) < 2 or len({p for _, p in vals}) < 2:
        return None
    v, p = np.array(vals).T
    return float(np.corrcoef(v, p)[0, 1])


# ---------------------------------------------------------------- scoring

def analyse(model, wav, kana, accent=None):
    """Per mora: best competing-mistake gain (log-likelihood over the target) and its message,
    plus how well the mora's own frames fit the target (mean log-prob)."""
    lp = model.logprobs(wav)
    base, first, last = viterbi(lp, emissions(lp, model, kana), kana)
    spans = moras(kana)
    gain = [(0.0, "")] * len(spans)
    for var, mi, msg in variants(kana):
        sc, _, _ = viterbi(lp, emissions(lp, model, var), var)
        if sc - base > gain[mi][0]:
            gain[mi] = (sc - base, msg)
    em = emissions(lp, model, kana)
    fit = [min(float(em[first[j]:last[j] + 1, j].mean()) for j in range(a, b)) for a, b in spans]
    acc = None
    if accent is not None:
        on = list(first)
        ends = on[1:] + [last[-1] + 1]
        acc = accent_score(wav, [(on[a], ends[b - 1]) for a, b in spans], accent)
    return dict(heard=greedy(lp, model), gain=gain, fit=fit, accent=acc)


def expected_moras(target, said):
    """Target mora indices where the deliberate mistake sits (±0)."""
    ops, ins = diff_ops(target, said)
    spans = moras(target)
    where = set()
    for mi, (a, b) in enumerate(spans):
        if any(o != "ok" for o in ops[a:b]) or any(ins.get(j) for j in range(a, b)):
            where.add(mi)
    return where


def load_set():
    items = {}
    for line in (HERE / "testset.psv").read_text(encoding="utf-8").splitlines():
        if line and not line.startswith("#"):
            f = line.split("|")
            items[f[0]] = dict(id=f[0], kind=f[1], ref=f[2], err=f[3], text=f[4], kana=f[5],
                               romaji=f[6], accent=int(f[7]) if f[7] else None)
    return items


MARGINS = [2, 3, 4, 5, 6, 8, 10]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--audio", required=True)
    ap.add_argument("--models", default="base,reazon,large")
    ap.add_argument("--verbose", action="store_true")
    args = ap.parse_args()
    audio = pathlib.Path(args.audio).expanduser()
    items = load_set()
    for name in args.models.split(","):
        model = Model(name)
        oks, errs, acc_ok, acc_err, secs = [], [], [], [], []
        for it in items.values():
            path = audio / f"{it['id']}.wav"
            if not path.exists():
                continue
            wav, sr = sf.read(path, dtype="float32")
            wav = wav.mean(axis=1) if wav.ndim > 1 else wav
            assert sr == 16000, path
            target = items[it["ref"]] if it["kind"] == "err" else it
            kana = to_hira(target["kana"])
            t0 = time.perf_counter()
            r = analyse(model, wav, kana, target["accent"])
            secs.append(time.perf_counter() - t0)
            g = [x for x, _ in r["gain"]]
            if it["kind"] == "ok":
                oks.append((it["id"], max(g), r))
                if r["accent"] is not None:
                    acc_ok.append((it["id"], round(r["accent"], 2)))
            elif it["err"] == "accent":
                if r["accent"] is not None:
                    acc_err.append((it["id"], round(r["accent"], 2)))
            else:
                want = expected_moras(kana, to_hira(it["kana"]))
                near = [mi for mi in range(len(g)) if any(abs(mi - w) <= 1 for w in want)]
                hit = max(g[mi] for mi in near)
                far = max([g[mi] for mi in range(len(g)) if mi not in near] or [0])
                errs.append((it["id"], it["err"], hit, far, r, kana))
            if args.verbose:
                worst = max(r["gain"])
                print(f"  {it['id']} {kana} heard={r['heard']} worst={worst[0]:.1f} {worst[1]}")
        print(f"\n== {name}: {len(oks)} correct takes, {len(errs)} mistakes, "
              f"{1000 * np.median(secs):.0f} ms median per take")
        print("   margin  caught  false-alarm takes")
        for m in MARGINS:
            caught = sum(h > m for _, _, h, _, _, _ in errs)
            fa = sum(x > m for _, x, _ in oks)
            print(f"   {m:5}   {caught:2}/{len(errs)}    {fa:2}/{len(oks)}")
        m = 5
        print(f"   at margin {m}: missed " + ", ".join(
            f"{i}({t} {h:.1f})" for i, t, h, _, _, _ in errs if h <= m))
        print("   false alarms: " + ", ".join(
            f"{i}({r['gain'][int(np.argmax([x for x, _ in r['gain']]))][1]} {x:.1f})"
            for i, x, r in oks if x > m))
        print(f"   accent corr correct: {acc_ok}\n   accent corr wrong:   {acc_err}")


if __name__ == "__main__":
    main()
