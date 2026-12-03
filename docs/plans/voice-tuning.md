# Tuning the pronunciation scorer to the learner's voice

Designed by Fable on 2026-12-03 from the logs of 1–3 Dec (numbers only; no recordings were used, and none may be).

## Evidence from the logs
These figures cover 486 single-kana attempts on 92 kana, at strictness Normal.
- **Flag rate:** 55.1% of attempts were flagged.
- **Gain is bimodal:** 27.6% are exactly 0, only 6.2% fall in the grey band (3.5–5), and the median of flagged attempts is 11.6. A global margin cannot fix this:

  | Margin | 5 | 7 | 10 | 15 | 20 |
  |---|---|---|---|---|---|
  | Flagged | 55% | 47% | 37% | 17% | 7% |

- **Gain size predicts nothing for this voice.** After a flag, the next try passed 40% of the time at gain 5–8, 38% at 8–11, 30% at 11–15 and 32% above 15.
- **Flags are per kana and persistent.** 6 kana never passed and 26 always did. All 12 sessions flagged 36–77% of attempts.
- **Repeated decodes:**
  - ず/づ→じゅう (gain 10–50)
  - を→ご (15–20)
  - た→だ (10–15)
  - が→うあ/ふあ (11–18)
  - の→どう
  - み→びい
- **"Consonant dropped" is mostly a scorer artifact.** Only 2 of 266 flagged non-vowel takes decoded as a bare vowel. Most decoded as an onset plus the vowel as a separate mora (ぎ→けい). The likely cause: a one-token target cannot use the held-vowel peak, while the bare-vowel rival can.

## Design
**0. Instrumentation.** Add the rival, the raw and adjusted gain, the margin and the verdict to the "attempt scored" log line. Also log a dispute event. Kana and numbers only.

**1. Fair vowel rival** (voice-independent, `ctc.rs`). For one-mora targets, score the target and each rival as `max(align(x), align(x + vowel_kana(x)))`. Keep the change only if the synthetic bench stays at 21/26 or more caught and 4/55 or fewer false alarms. Add synthetic held-kana takes to the bench.

**2. Per-pair tuning** (`score/tune.rs`, saved as `tuning.json` next to `progress.json` in the app data dir).
- **Key:** `"が>あ"`, in scored hiragana, so katakana drills share it. Applies to one-mora targets and `Fault::Sound` only; length, pitch, Unrelated and words are unchanged.
- **Hook:** `Check` gains `rivals: Vec<(mora, said, gain)>`. `Check::tuned(&Tuning)` keeps, per mora, the rival with the largest `gain − extra`. The verdict, the grey band and `Limits` stay untouched. `session.rs` needs one `.map(...)` after `checker.check`.
- **Formula:** `extra(t,r) = min(cap, guard, cal + bump) × (M_strictness / 5)`, where:
  - `cap` is 10 when the rival keeps the target's vowel (consonant drop, voicing, other consonant), and 4 when the vowel changes or a yoon is flattened.
  - `cal = clamp(P75(own) + 1 − 5, 0, cap)`. `own` is the last 8 gains of r over t from voice-check takes of t, with at least 3 needed.
  - `guard = max(0, min(rival_side) − 3 − 5)`. `rival_side` is the gain of r over t on takes where the learner was asked for r and passed, with at least 2 needed. Without a guard, extra is capped at 5. The guard keeps the threshold 3 below the learner's own real rival, so ず→じゅう at 35–50 stays flagged.
- **Disputes:**
  - `LastMiss` carries `(pair, raw gain)` with `#[serde(default)]`.
  - Each "I said it right" on a Sound miss adds +2 to `bump`, up to a maximum of 6.
  - At most one bump per pair, and three tuning disputes, per drill.
- **Tightening:** 5 recall passes on t with raw gain ≤ 3.5 against r lower `bump` by 2. Retry passes never loosen anything.
- **Undo:** `tuning` is part of the `Undo` snapshot.

**3. Voice check** (opt-in, `voicecheck.rs`).
- Twelve takes: the 5 vowels twice, then the 7 started kana with the most misses, three times each. Each kana is said after Emily, and nothing is graded.
- Only gains are stored. Audio stays in RAM, as it does today.
- Running it again replaces `cal`.

**4. Commands.**
- Phrases in `heard.rs`: "voice check" and "reset my voice tuning".
- A tool action `tuning`, with mode `calibrate|reset|status`.

## What the learner hears
- **Offer** (once, after the second dispute or five misses in a drill): "I may be mishearing your voice. Want a one-minute voice check? I keep only numbers, never recordings."
- **During:** "Say each one after me. 「あ」." then "Got it."
- **End:** "Done. I'll go easier on 「が」 and 「た」. I still can't tell your 「ず」 from 「じゅ」, so we'll practise that."
- **Dispute:** "Okay, counted as right. I'll listen more carefully for that one." At the cap: "Counted as right. I can't loosen 「が」 further; try the voice check."
- **Reset:** "Done, I've forgotten your voice tuning."

## Persistence
`tuning.json` looks like `{"version":1,"pairs":{"が>あ":{"own":[..],"rival_side":[..],"bump":2,"clean":0}}}`.
- Every field has a serde default, and gains are rounded to 0.1.
- A missing file means today's behaviour. A corrupt file is renamed `.bak`.

## Tests (synthetic numbers only)
- **`tune.rs`:**
  - Empty tuning changes nothing.
  - own [11,14,16] with rival_side [27,31] gives 10; with [14,15] gives 6; a single sample gives 5; [7,8] gives 0.
  - Disputes go +2, +2, +2, then stop. The vowel-change cap is 4.
  - Five clean passes give −2.
  - Raw gain 30 is still flagged at the maximum extra. が>ざ is not affected by が>あ.
  - Strictness scaling works. `{}` loads, a corrupt file becomes `.bak`, and reset empties the tuning.
  - The file holds only kana keys and numbers.
- **`ctc.rs`:**
  - A weak onset plus a vowel peak no longer yields あ, but a true bare あ for が is still flagged.
  - `rivals` lists every rival, and `tuned` picks by adjusted gain.
- **Drill and session:**
  - After a dispute, the same take passes.
  - The per-drill limit holds.
  - A taken-back turn reverts the tuning.
  - The voice check writes numbers only.
- **Ignored bench:** catch and false-alarm rates at margins 5, 10 and 15.

## Expected effect (upper bounds from the logs)
- Disputes only: about 32% flagged.
- After the voice check: about 17% flagged.
- The vowel-rival fix comes on top; its size is not measured.

## Order
0, 1, 2, disputes, then the voice check. Start after the katakana work has landed.
