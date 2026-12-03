# One data-driven drill engine for the Japanese tutor

Designed by Fable on 2026-12-03. The owner's bar: "super smart and general purpose, like a top teacher; no mess in the code". The model writes the content and the engine runs it. Drill turns stay local, with zero tokens and grading by ear. Kanji, words, grammar and anything custom need data, not new code.

## Findings
- **The N5 kanji list must be embedded.** It cannot be derived from the pack, because N5 pack words use 635 distinct kanji. Every kanji in a ~100-kanji N5 list has at least one N5 pack word (14 have only one).
- **The pack has reading errors.** Examples: 肉→ブタにく, 野菜→トマト, 地図→マップ, 四→"し/よん", and 4 readings that are not pure kana. The pack cannot be the only source of truth, so fix these in `build_pack.py` output as well.
- **The pack has no frequency data.** The order is `level, lesson, order`. Useful extras: `exampleJp/En` on 1,478 words, `verbGroup` on 425 verbs, and `pos`. The 79 grammar points have no example sentences.
- **Readings already come from the voice.** `reading.rs` gets reading and accent from VOICEVOX's Open JTalk (`Analyzer`), and `spoken_kana` already handles disagreement between the pack and the voice.
- **`drill.rs` is one state machine with `Kind::{Kana, Word}` branches.** The miss ladder, grey band, dispute, retry, pause, undo and save live there and in `session.rs`.
- **The scorer is never available on Windows.** `audio_graded` makes the transcript English-only at beam 1.

## 1. Items and kinds
The tool param `cards` takes entries of two forms:
- **A bare string:** a pack word. The engine fills in everything else.
- **An object `{t, r?, en?, k?, hint?, fill?, tag?}`:**
  - `t` is the text shown (a cloze uses ＿);
  - `r` is the reading, which the engine derives and verifies;
  - `en` is the meaning, or accepted answers like `"eat|to eat"`;
  - `k` is the kinds;
  - `hint` is a cue or mnemonic;
  - `fill` is the cloze answer;
  - `tag` is the topic, e.g. `grammar:は`.

There is one source of truth, `enum Kind` with `const fn spec() -> KindSpec { cue, answer, ladder, records, prompt }`. A new kind is a new table row, not new code.

| Kind | Card / Emily | Learner | Grader | Recorded |
|---|---|---|---|---|
| `read` | text, no ruby; "Read this one." | reading | scorer | yes |
| `say` | English; "How do you say…?" | Japanese | scorer + pitch | yes |
| `mean` | text + ruby | English | text match | on request |
| `listen` | Emily says 「r」, card hidden | English | text match | on request |
| `cloze` | sentence with ＿ + English | filler or whole sentence | scorer (`check_any`) | yes |
| `echo` | sentence + ruby + meaning; "Repeat after me" | Japanese | scorer + fluency | no |
| `pair` | two confusables side by side | the second | scorer | no |
| `note` | a teaching line | "okay" | none | no |

- **Existing drills map onto the table:**
  - Kana is `read` plus the kana planner's Meet, Rule and Contrast steps.
  - `pair` is today's Contrast, generalised to words (おばさん/おばあさん).
  - `note` is today's Rule, with the text taken from the item.
- **English answers** (`grading/text.rs`, pure functions):
  - Normalise: lowercase, drop "a/the/to", light stemming.
  - Right when an accepted answer is a contiguous run in the transcript. Accepted answers are the model's `en` plus the pack meaning split on `/ , ;`.
  - Low confidence or an empty transcript gets "I didn't catch that", not counted.
  - Edit distance 1–2 is the grey band: ask once more.
  - Otherwise: `I heard "meet". Not quite.`, then the cue ladder.
- **Listening for English steps:** `listen_policy` sets `audio_graded: None` and `languages: ["en"]`, and passes the whole set's accepted answers as `vocabulary`.
- **When an item can't be graded locally** (no scorer, or a target over ~14 moras): "I can't check that by ear. It's 「…」. Did you get it?" The answer is recorded as self-reported, never better than Hard, and the recap says "by your own count".

## 2. Verification (`items/verify.rs`, pure, fake `Analyzer`)
`verify(t, r, pack, analyzer, dict) -> (kana, Trust)`, comparing with `same_sound` (long-vowel spellings, は/わ, へ/え, を/お, づ/ず). The sources, in order:
1. An all-kana `t`.
2. The pack readings (all entries; non-kana readings are skipped).
3. The analyzer reading.

How the model's `r` is handled:
- **`r` omitted:** use the pack reading, else the analyzer reading.
- **`r` matches a source:** the item is verified.
- **`r` contradicts every source:** it is replaced by the source reading, and the tool result tells the model ("食べる: reading set to たべる").
- **No source at all:** `Trust::Unverified`.
  - The card footer says "reading not confirmed", and Emily says once "I'm going by the reading I was given."
  - The item is practised but never recorded until verified. It is re-checked on load.

The voice speaks the scored kana. Meanings come from the pack when the word is in it. A model-written mnemonic is stored as a memory aid and never presented as fact.

KANJIDIC2/KRADFILE (EDRDG, CC BY-SA) are optional: an `Option<&KanjiDict>` loaded from `<data>/ja-dict/` if present. They are downloaded only after the owner says yes, with attribution.

## 3. Progress and scheduling (`srs/`)
- **Storage:** the same `progress.json`.
  - `Entry` gains `#[serde(default)]` fields `s` (stability in days), `d` (difficulty) and `last`.
  - `box` is still written (bucketed from `s`), so old code keeps working.
- **Scheduler:** `schedule::next(entry, Grade, today)` is pure and FSRS-style, with the published default weights pinned by known-vector tests.
- **Grades:**
  - Good is a clean recall.
  - Hard is right after a cue, a grey-band pass, or a self-report.
  - Again is a reveal.
- **Migration:** `s = INTERVALS[box]`, and `d` comes from wrong/(correct+wrong).
- **Keys:**
  - Legacy keys are untouched: a bare word is `say`, a bare kana is `read`.
  - New facets: `r|食べる`, `c|…`, and `k|食` for the kanji itself.
- **Deck:** `deck.json` stores only model-authored items, by key. Pack and kana items are rebuilt from their key.
- **One queue:** `queue::due` resolves every due key to an item. `start focus=review` mixes kana, words, kanji and grammar with zero model tokens.

## 4. Teaching method (`curriculum/`)
- **Sessions:** one stated goal ("6 reviews, 3 new"), at most ~12 recorded items. The recap card gives right/total, what comes back, and a streak only from real `last` dates.
- **Interleaving:** due reviews are mixed so no two adjacent items share a `tag`. Logged confusions and same-reading items are deliberately paired via `pair`.
- **New items:** in groups of 3. First `echo` in context, then 2–3 other steps, then a recorded retrieval, then an end-of-session Retry.
- **Cue ladder per kind:** cue (item `hint` or first mora), then partial (た＿る), then reveal and say, then retry later.
- **Context at i+1:** `context::fits(example, known)` uses a pack example only when every kanji outside the target is already started and the example is ≤14 moras. Otherwise the word is taught alone.
- **Order:** frequency-first, using the pack's lesson order as a proxy. A rank column in `build_pack.py` could come later.
- **Kanji flow, zero tokens:** `start focus=kanji`, after hiragana. For each kanji:
  1. A `note`: the hero glyph, a pack word the learner already knows, and the keyword.
  2. `echo`.
  3. `read` on 1–2 pack words whose other characters are kana or kanji already met.

  On request, the model adds a component mnemonic as `hint`, saved once.
- **Grammar:**
  - `curriculum/grammar.rs` generates ます/て/ない/た `say` items from `verbGroup` and adjective `pos` by a rule table. Each generated form must pass `verify`, or it is dropped.
  - Particle clozes are written by the model once per pattern, verified, and saved.
  - Counters come later.
- **The model's role:** the `start` result gains a menu line, e.g. `Due: 6 kana, 4 words, 2 kanji. Next new: row m; words lesson 2; kanji 食 飲 見; grammar は.` The model chooses a focus, or sends `cards` for anything custom.

## 5. Speaking assessment
- **Already there:**
  - per-mora goodness of pronunciation, from CTC alignment against competing mistakes (`ctc.rs`), with the grey band and per-voice tuning;
  - mora length (`length.rs`);
  - pitch accent, single-phrase only (`pitch.rs`);
  - mora-specific feedback with replay of the model voice.
- **Missing:** sentence fluency, an intelligibility score, and multi-phrase pitch.
- **Next: `score/fluency.rs`.**
  - A pure function over `spans` and `heard`: moras per second, longest gap, and the share of target moras found in the free decode.
  - Used on `echo` only, and never recorded: "You paused after 「は」; try it in one breath: 「…」."
  - Silent when the alignment is unreliable.
- **Then:** multi-phrase pitch, but only once the synthetic bench meets the existing bar.

## 6. Fit with existing behaviour
- **Unchanged:** retry, the 3-in-4 pass (it gates new items), tips, grey band, dispute, tuning, take-back, `show` and side questions keeping the drill, rules-once.
- **Small changes:**
  - `expects_short_answer` is true for targets of ≤2 moras.
  - `FIXED_LINES` gains the new fixed prompts.
  - `Drill::note` names the step kind.
- **Word drill: replaced.** It becomes the `say` preset (echo ×3, then recall), and the `Kind::Word` branches go.
- **Kana drill: behaviour kept.** It becomes a planner on the shared engine.
- **Saved drill:** `drill.json` gets a `version`. An old one is dropped, which costs at most a same-day resume.

## 7. Tool spec
- Add action `drill`, focuses `kanji|grammar|review`, and `cards` (~250 chars).
- The card grammar goes in one teaching rule and in error messages, not in the schema.
- A test pins the spec at its current size + 350 chars. The rules test moves to 13 lines and under 2,900 chars.

## 8. Module layout
- `items/{mod,parse,verify,deck}.rs`
- `grading/{mod,speech,text}.rs` (`speech` takes `sound_hint`, `pitch_hint` and `mora_map` out of `drill.rs`)
- `engine/{mod,plan,cards,lines}.rs` (`drill.rs` split)
- `srs/{mod,schedule,queue}.rs` (from `progress.rs`)
- `curriculum/{mod,kanji,context,grammar}.rs` (item selection out of `session.rs`)
- `kana/{rows,hints,tips}.rs` (moved)
- `score/fluency.rs`

`session.rs` keeps only state and turn routing. `Checker` gains `check_any(audio, &[kana])`, which runs the model once.

## 9. Phases
- **Phase 0:** mechanical split with no behaviour change. Existing tests move with their code and pass.
- **Phase 1 (MVP):**
  - the kind table, with `read`, `say` and `mean`;
  - verification and the deck;
  - the `drill` action, unified review and the scheduler;
  - the kanji flow;
  - the word drill replaced.
- **Phase 2:**
  - `cloze`, `listen`, and `echo` with fluency;
  - word `pair`;
  - conjugation generators;
  - the self-check path.
- **Phase 3:** optional KANJIDIC/KRADFILE, multi-phrase pitch, counters.

## Tests
All tests use synthetic data, a fake checker and analyzer, and tempdirs. No recordings and no user data.
- Verify: agree, conflict, unverified, は/わ, and the pack-error words.
- Text grading: synonyms, embedded answer, low confidence, near miss.
- Scheduler: known vectors; an old `progress.json` loads and round-trips.
- Deck: persistence, and resume without re-sending cards.
- Mixed queue ordering.
- Kanji list: every kanji has a pack word.
- Generated conjugations all verify.
- Spec char pin.
- Every fixed line is listed.
- An unverified item is never recorded and always announced.

## Decisions
1. **Scheduler: FSRS-style.** It spaces better and handles late reviews.
2. **KANJIDIC2/KRADFILE: waiting on the owner's OK** (download, CC BY-SA, a few MB).
3. **Without the scorer (Windows):** self-check, recorded as Hard at best.
4. **Recognition facets (`mean`, `listen`):** not separate review entries. One entry per word, plus `read` for kanji words.
