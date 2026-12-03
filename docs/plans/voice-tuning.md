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

## Paired voice check (2026-12-03)

Designed from one real session (125 single-kana attempts, Normal, 49 flagged). Numbers only.

### Why
- 34 of the 49 flags had a gain of 11–29. The most extra any pair can get is 10, so no tuning could reach them.
- The check only asked for the target kana, so `rival_side` (the guard) was almost never filled.
- Without the learner's own rival, the scorer cannot tell a voice bias (み heard as び) from a real slip (と said as ど).

### The idea
The check asks for both kana of each problem pair, three times each. A take is then judged by which of the learner's own two sounds it is nearer to. If the two sounds are clearly apart, the pair's threshold sits between them, above today's cap. If they are not, Emily says so and teaches the sound.

### 1. Which pairs (`voicecheck.rs`, `session/voice.rs`)
- Source: `progress.confusions()`. It already counts every wrong-sound miss (fixed variants and heard rivals alike), once per kana per drill.
- New `voicecheck::pick(confusions, eligible) -> Vec<(String, String, u32)>`: fold both scripts into one pair with `tune::pair_key` (add the counts, ask in the script counted more), keep pairs with count >= `PAIR_COUNT_MIN` (2) that pass `eligible`, sort by count then key, take `MAX_PAIRS` (4).
- `eligible` is built in a new `Shared::voice_pairs(&State)`:
  - both kana are one mora and `table.is_kana`;
  - `ctc::lists(t, r)` is true;
  - the pair is not settled: `!tuning.measured(t, r) || tuning.is_mixed(t, r)`.
- New `pub fn ctc::lists(target, said) -> bool`: `variants(target)` has `Fault::Sound(said)`. Only then is the rival's gain known on every take. Heard-only rivals (つ>じゅ, つ>きゅ) are not eligible; they keep the old rule and the つ tip.
- `voicecheck::plan(pairs) -> Vec<String>` replaces the old plan: `ROUNDS` (3) rounds; in each round every pair gives its target then its rival, and a kana already asked in that round is skipped. At most 24 takes, about 90 seconds. Interleaving stops three takes in a row from looking steadier than they are.
- The fixed vowel block is removed. A vowel is asked only when it is in a chosen pair (が>あ).
- No pairs: "voice check" answers `NOTHING_TO_CHECK`.

### 2. What one take measures (be exact)
- For pair `t>r` the one number is **the gain of r over t**, read from `check.rivals` of the audio checked **as an attempt at t**. This is the number the drill compares with the margin.
- A take of t puts it in `own` (should be low). A take of r puts it in `rival_side` (should be high). Nothing is negated.
- Checking a take of r as an attempt at r gives the gain of t over r, which is the same number with the sign flipped. Do not store that one.
- How: `VoiceCheck::targets()` returns the asked kana first, then the target of every chosen pair whose rival is the asked kana. `answer_voice` calls `checker.check_each(audio, &targets)` (one model run). The first check decides "heard or not", as today.
- `VoiceCheck::record(&[Check])` pushes `(t, r, asked_target: bool, gain)` into `results`:
  - from the first check, every mora-0 rival of the asked kana, with `asked_target = true` (each rival once: one that is listed and also heard is tried twice by the scorer);
  - for each chosen pair whose rival was asked, r's gain from the check whose `target` is t, with `asked_target = false`.
- Every usable take counts, not only passed ones. Dropping rival takes that "failed" would hide the overlap we look for. Remove `Take`, `passed` and `PASS_MARGIN`.

### 3. Threshold (`score/tune.rs`)
New constants: `VERSION = 2`, `pub PAIRED_MIN = 3`, `SEP_K = 2.0`, `SPREAD_FLOOR = 3.0`, `PLACE = 0.5`, `PLACE_MIN = 0.3`, `PLACE_MAX = 0.7`, `PAIRED_CAP = 20.0`, `PAIRED_VOWEL_CAP = 12.0`.
- `hi = max(own)`, `lo = min(rival_side)`.
- `s = max(SPREAD_FLOOR, pooled sd)`, with pooled sd = `sqrt((SS(own) + SS(rival_side)) / (n_own + n_side − 2))`.
- **Separable** when both lists have at least `PAIRED_MIN` gains and `lo − hi >= SEP_K × s` (so a gap of at least 6).
- `place = clamp(PLACE × margin / 5, PLACE_MIN, PLACE_MAX)`: 0.3 Strict, 0.5 Normal, 0.7 Gentle.
- `threshold = hi + place × (lo − hi)`. At Normal this is the midpoint.
- `paired = clamp(threshold − margin, 0, min(cap, lo − GUARD_SLACK − margin))`.
  - `cap` is `PAIRED_CAP` when the rival keeps the target's vowel, `PAIRED_VOWEL_CAP` when the vowel changes or a yoon is flattened. Split `cap_for` into `keeps_vowel(t, r) -> bool` and use it for both rules.
  - The cap is the hard ceiling at every strictness. It is lower for a vowel change because a vowel heard as another vowel is worth teaching, not hiding.
- `limit()` returns `legacy.max(paired)`; `paired` is 0 when not separable. The old formula is unchanged, so two takes a side, disputes and old tests behave as before.
- Gains below 0 are stored as 0, as today.

New and changed functions:
- `measured(t, r) -> bool`: both lists have at least `PAIRED_MIN`.
- `is_mixed(t, r) -> bool`: `measured` and `max(own) > BASE_MARGIN + limit(t, r, BASE_MARGIN)`: after all tuning, one of the learner's own careful takes would still be flagged.
- `mixed() -> Vec<(String, String)>` replaces `unresolved()`. Delete `unresolved` and `wants`.
- `eased()` leaves out mixed pairs.
- `clear_pair(t, r)` empties both lists of one pair. Delete `clear_voice_check`.
- `finish_voice_check` keeps a pair when it has a bump, or `limit > 0`, or it is `measured` (mixed, or clear: a clear pair dropped here would be offered again in every practice).
- `status()` adds the mixed ones: `1 sound eased (み); 1 to practise (と)`.

`VoiceCheck::finish`: group `results` by pair.
- A chosen pair is stored only with at least `PAIRED_MIN` takes on both sides: `clear_pair`, then `add_own` / `add_rival_side`. Fewer takes: the pair stays as it was.
- Any other rival of an asked kana with 3 own takes, one of them above 0, is stored own-only as today (old rule, at most 5), unless an earlier check `measured` that pair: own takes alone must not wipe its rival side.
- A check replaces only the pairs it measured. Earlier pairs stay.

### 4. A mixed pair in the drill
- Stored: only the two lists. Mixed is worked out from them.
- The pair is flagged honestly at whatever threshold the rule allows.
- `ctc::Picked` gains `mixed: bool`, set in `Check::tuned` from `tuning.is_mixed`. Add it to the "attempt judged" log line.
- `engine/grade.rs`, `sound_miss`: the tip is said on the first miss when `check.picked` is mixed, otherwise on the second as today. Still once per item per drill (`tipped`).
- New rule for every item: `ITEM_MISS_LIMIT = 3` in `engine/mod.rs`. In `Drill::miss`, once `miss_counts[key] >= ITEM_MISS_LIMIT`:
  - a practice miss moves on at once with the existing "Let's move on; we'll come back to 「と」.";
  - the `Retry` at the end of the drill stays (review, 2026-12-03): a recall miss plus two practice misses is already three, so dropping it would take the one spaced try from exactly the items that need it, and make "we'll come back" untrue. At the limit the retry is a single try. Worst case per item: 4 misses, one of them after a break (was 5).
  - Recall is still graded and recorded.
- Disputes still work. On a mixed pair they stop at the guard and say the existing "I can't go any easier on 「と」. Let's practise it."

### 5. The offer (`Shared::tune`)
- Offer when all hold:
  - not yet offered in this practice, and the checker is available;
  - `voice_pairs` has a pair that is not `measured`;
  - either `Drill::struggling()`, or this step logged a confusion (`step.confusion`) whose pair is in `voice_pairs`, unmeasured, with count >= `OFFER_COUNT` (3).
- This replaces the `!calibrated()` test. Delete `calibrated` if nothing else uses it.
- Log lines (kana and numbers only): `"voice check offered"` (`pair`, `count`, `reason` "struggling"|"habit"); `"voice check started"` (`pairs`, `takes`); `"voice check pair"` (`pair`, `own`, `rival_side`, `extra`, `mixed`).

### What the learner hears
- Offer: "I may be mishearing your voice. Want a ninety-second voice check? I keep only numbers, never recordings." (only `OFFER[1]` changes)
- During: unchanged.
- End, about this check's pairs only:
  - eased: "Done. I'll go easier on 「み」 and 「た」."
  - mixed (the first one, with its tip): "Your 「と」 sometimes sounds like 「ど」 to me, so we'll work on that. Tip: …"
  - neither: the existing `CLEAR_LINE`.
  - no pair had three takes a side (and no other sound was eased): `TOO_FEW_LINE` = "I didn't get enough clear takes, so nothing changed."
- Nothing to check: `NOTHING_TO_CHECK` = "I have no mixed-up sounds to check yet."
- Add the new lines to `voicecheck::FIXED_LINES`.

### Tips to add (`kana/tips.rs`, English only, 100 characters at most)
- Exact pairs in `PAIRS`:
  - す>し: `It's a plain S, like in "sue", then a short "oo". No "sh".`
  - そ>し: `It's a plain S, like in "so". No "sh".`
  - つ>ち: `Say T and S together, like the ts in "cats", then a short "oo". No "ch".`
- Row tips, only when the rival is outside the row (extend `row_tip` to take `said`):
  - まみむめも: `It's an M: close your lips and hum through your nose, then open.`
  - なにぬねの: `It's an N: press your tongue behind your top teeth and hum through your nose.`
- Last fallback `vowel_tip`, when the last romaji letter of target and rival differ, by the target's vowel:
  - a: `End with a wide open "ah", like in "father".`
  - i: `End with "ee", like in "see".`
  - u: `End with a short "oo", lips relaxed, not rounded.`
  - e: `End with "eh", like in "bed".`
  - o: `End with a short "oh", lips a little rounded.`
- Order in `sound_tip`: exact, voicing, `TARGETS`, row, vowel.
- The test "a pair with nothing to say" must use か>さ instead of あ>え.

### Persistence
- `tuning.json` gets `"version": 2`. `Pair` has no new field.
- Migration in `Tuning::load`: a file with version below 2 loses `own` and `rival_side` (biased: passed takes only) and keeps `bump` and `clean`.
- Missing file, `{}` and corrupt files behave as today.

### Tests (synthetic numbers only)
- **`tune.rs`** (own, rival_side, expected extra at margin 5 unless said):
  - [12,14,17] and [30,33,38]: 18.5; 17.9 at margin 3; 19.1 at margin 7. Raw 23 passes, raw 24 is flagged.
  - [10,12,13] and [36,40,44]: 19.5; 20.0 at margin 7.
  - も>ま [8,10,11] and [20,24,26]: 10.5. With [17,18,19] and [40,45,50]: 12.0 and mixed.
  - [6,8,18] and [22,30,35]: gap too thin, old rule gives 4, mixed.
  - [0,0,14] and [12,20,25]: 0, mixed.
  - [6,7,8] and [11,12,13]: 3, not mixed.
  - [0,2,3] and [1,4,6]: 0, not mixed.
  - [12,12,12] and [17,17,17]: gap under the floor, old rule gives 8.
  - [12,14,17] and [30,33]: 10, the old cap.
  - `eased()` leaves out mixed; `finish_voice_check` keeps them; `clear_pair` empties one pair only.
  - A version 1 file loads with empty lists and the bump, saves as version 2.
- **`ctc.rs`:** `lists("み","び")`, `lists("と","ど")` true, `lists("つ","じゅ")` false; `tuned` sets `picked.mixed`.
- **`voicecheck.rs`:** `pick` folding/filters/order; `plan` interleaving, 24 max; `record` files by kana asked; `finish` partial pairs untouched, replaces only measured pairs; the four end lines.
- **`tips.rs`:** the eight pairs have a tip; all tips short English; か>さ has none.
- **`engine/tests.rs`:** mixed pair tip on first miss, once; third miss moves on and keeps its Retry, which is one try; recall miss still recorded.
- **`tool/tests.rs`:** offer on third logged confusion of a listed pair, once, not for a measured pair; full paired check writes only kana keys and numbers and eases the pair; overlapping check says the mixed line and next miss carries the tip; taken-back turn reverts tuning; update old offer wording and vowel-block tests.

### Known risks
- Easing one pair may expose the next-best rival.
- Careful takes may not match drill takes; many pairs may come out mixed (honest, but flags fall less).
- Three takes a side is thin; the floor and factor are judgement calls.
- Upper bound: top four eligible pairs hold 16 of 49 flags (39% → ~26%).
- Heard-only rivals (つ>じゅ) and vowel pairs above 12 (そ>し) stay flagged on purpose.

### Order
Tips; tune.rs rule and migration; `ctc::lists` and `Picked.mixed`; voicecheck pick, plan, record, finish; session wiring, offer and logs; drill rule; tests with each step.
