# Emily Japanese tutor — plan

Goal: Emily teaches the user spoken Japanese from zero (target: work in Japan). She does three things:
- she makes you speak, and she shows and reads kana and kanji;
- she scores your pronunciation and tells you the one thing to fix;
- she tracks your progress.

She talks to you in English. Every Japanese word she says is spoken by a native-sounding Japanese voice, switched automatically mid-sentence.

The tutor is the **first plugin**. Emily gets a small plugin system so that later abilities can be added, or unplugged, without touching her core.

Everything runs locally and free. Only the conversation itself goes to DeepSeek, as normal chat does today, and practice turns skip DeepSeek altogether (see below).

## Decisions so far (2026-12-01)

| Topic | Decision | Why |
|---|---|---|
| Japanese voice | **VOICEVOX core 0.17** (MIT engine, free voices) with **No.7 (announcer style)**, speed 0.9. Credit "VOICEVOX:No.7" shown in the tutor card. | Natural neural voice. It can say any word with the exact pitch accent we choose. Kyoko (basic) sounded robotic. |
| Readings and accent of any sentence | VOICEVOX's built-in OpenJTalk dictionary | Tested: 雨/飴, 箸/橋, 柿/牡蠣 and phrases came out right. It read 日本 as にっぽん, so when the reading is known we pass the kana and accent ourselves. Nihongo Path's pitch-accent field turned out to be empty, so it cannot be the source. |
| Pronunciation scorer | `wav2vec2-large-xlsr-japanese-hiragana` (Apache-2.0), exported to ONNX int8: **319 MB, about 62 ms per sentence** | Best of four candidates (below). |
| Scoring method | **Competing mistakes**: for each mora, build the likely learner mistakes and check whether one fits the audio clearly better than the correct version | Free decoding (letting the model write down what it "heard") gave many false alarms, as the Mandarin prototype did. Competing mistakes also name the exact error ("you said きて, not きって"). |
| Speech recognition | whisper large-v3-turbo, as now. Forced to Japanese only while waiting for an attempt. | Already loaded; good Japanese. |

### Phase 0 results so far (synthetic voices; your recordings are the real test)

Test set: `tools/pronounce-ja/testset.psv`, made of:
- 40 N5 sentences said correctly;
- 15 words for pitch accent;
- 31 deliberate mistakes: long vowels, っ, ん, close sounds, a wrong word and wrong accents.

On Kyoko audio, at strictness 5:

| Model | Size | Mistakes caught | Correct lines falsely flagged |
|---|---|---|---|
| large hiragana, int8 | 319 MB | **21/26** | **4/55** |
| large hiragana, fp32 | 1.26 GB | 21/26 | 6/55 |
| base hiragana | 378 MB | 6/26 | 4/55 |
| ReazonSpeech aligner (int8) | 359 MB | 17/26 | 33/55 (its outputs are mostly kanji) |

- **Still missed:** two long vowels cut short (おばあさん→おばさん, おじいさん→おじさん) and ご→こ. A duration check will be added for long vowels.
- **VOICEVOX audio** (3 voices, same test set): sound checks catch 19–22 of 26 mistakes, with 2–5 of 55 correct lines falsely flagged at strictness 5. The usual misses are つ→す/ちゅ and が→か. These need a closer look on real speech, maybe a dedicated check.
- **Accent check:** the pitch tracker works where the audio carries the pattern. はし high-to-low vs low-to-high is told apart in both directions. VOICEVOX barely changes the pitch of a vowel-initial word like あめ when said alone, so those synthetic cases prove nothing. Real recordings decide.
- **Pass bar:**
  - at least 80% of length and accent mistakes caught;
  - at least 70% of sound mistakes caught;
  - at most 1 false alarm per 10 correct lines;
  - under 300 ms per line;
  - model 400 MB or less.

## Plugin system (in Emily's core)

A plugin is a Rust crate that implements one trait. `app/src/plugins.rs` is the only file that lists plugins. Each plugin sits behind a cargo feature (`plugin-japanese`) and a config switch:

```toml
[plugins.japanese]
enabled = true          # false = unplugged: no tools, no prompt text, no model loaded
voice = "voicevox:No.7/announce"
```

**Unplugging costs nothing.** A disabled plugin adds:
- zero tool schemas;
- zero prompt tokens;
- zero memory;
- zero startup time.

The core never names a plugin. Plugins never reach into core internals; they only use the hooks below.

```rust
pub trait Plugin: Send + Sync {
    fn id(&self) -> &'static str;                        // "japanese"
    /// Tools the LLM can call. Keep this small and stable: the tool list is part of the
    /// cached prompt prefix. Long instructions go in tool results, not here.
    fn tools(&self) -> Vec<Arc<dyn Tool>>;
    /// Claim a user turn before the LLM sees it (practice attempts, quiz answers).
    /// Return None to let the turn go to the LLM as usual.
    fn handle_turn(&self, turn: &UserTurn, cx: &PluginContext) -> Option<TurnReply>;
    /// A short note for the next LLM request (what happened in claimed turns),
    /// using the same channel as today's background-task note.
    fn note(&self) -> Option<String>;
}
```

The hooks are small and generic, so any future plugin can use them:

| Hook | What it gives a plugin | Tutor uses it for |
|---|---|---|
| `tools()` | normal `Tool`s (existing trait) | `japanese_practice`, which starts or stops a session and returns the lesson instructions as a tool result, so they are cached in history and never in every request |
| `handle_turn()` | answer a turn locally, with zero tokens and about 0.3 s | scoring an attempt and speaking the templated fix |
| `UserTurn.audio` | the 16 kHz samples of what you just said, next to the transcript | the pronunciation scorer |
| `ListenPolicy` (set through `PluginContext`) | languages, forced language, end-of-turn pause, barge-in on/off | ja + en; force ja while waiting for an attempt; 1.2 s pause so a learner can think |
| `Card` (overlay) | a simple card: title, rows of coloured text segments, credit line | kana, kanji, romaji, mora map (green/yellow/red), pitch line |
| voices | per-language TTS backends (existing `[tts.voices]`) | new `voicevox` backend in `emily-tts`, so Japanese everywhere in Emily uses No.7, not only in the tutor |
| `LazyModel` | load on first use, unload when idle (existing) | the scorer model and VOICEVOX models |
| data dir | `~/Library/Application Support/emily/plugins/<id>/` | progress database, content pack |

Built-ins such as weather and timers stay as they are. The plugin system is for optional abilities.

## How a practice session flows

1. You: "Let's practice Japanese." The LLM calls `japanese_practice(start)`. The tool:
   - sets the ListenPolicy;
   - loads the scorer (about 0.5 s);
   - returns today's plan and the teaching rules, short, as the tool result.
2. Emily, in English: "Repeat after me: **おばあさんは元気です**." The Japanese part is spoken by No.7, and the card shows kana, kanji, romaji and the meaning.
3. You say it. The plugin's `handle_turn` claims the turn, because an attempt is expected:
   - Score: understood (whisper), sounds, length and pitch.
   - Template feedback: "Almost! Make おばあさん longer: o-ba-**a**-san." Then No.7 plays the word. Retry, slow, or next.
   - No LLM call, so about 0.3 s and zero tokens.
4. Questions ("why is it は not わ?"), role-plays and small talk go to the LLM as normal. The plugin's note tells it briefly how the drills went, for example "5 attempts, weak: long vowels".
5. "Stop practice" restores the normal ListenPolicy. The scorer unloads after 5 idle minutes.

Activities:
- **repeat after me** (shadowing);
- **say it in Japanese**, from an English meaning;
- **reading quiz**: kana or word shown, you read it aloud;
- **spelling**: shown and read mora by mora;
- **role-plays** (konbini, self-introduction, job interview);
- **daily 10 minutes**: due words plus weak sounds.

Content comes from Nihongo Path, exported once into a read-only content pack:
- vocabulary and kanji, with English meanings;
- grammar;
- sentences.

Teaching language: English only. No Vietnamese, as the user asked on 2026-12-01.

## How scoring works

Emily always knows the target. She measures:

| Check | How |
|---|---|
| **Understood** | whisper's Japanese transcript vs the target, compared in kana |
| **Sounds** | competing mistakes per mora: つ→す/ちゅ, ず→じゅ, ざ→じゃ, voiced↔voiceless (が/か, だ/た…), ひ→し, ら-row, ゃゅょ dropped or split (びょ→びよ). Reported only above the tuned margin. |
| **Length** | competing mistakes (っ dropped/added, long vowel cut/added, ん dropped) plus mora durations from the alignment, compared with the attempt's own typical mora (so your speaking speed does not matter) |
| **Pitch accent** | own YIN pitch tracker → pitch steps between moras, compared with the dictionary accent. Scored lightly, on single words only. |

Result:
- 0–100 overall, plus the four sub-scores;
- a mora map on the card;
- **one** spoken fix at a time.

## Phases

### Phase 0 — prove the scorer (in progress)

- [x] Test set + recording helper (`tools/pronounce-ja/record.py`; you run it, about 15 minutes)
- [x] Bench (`tools/pronounce-ja/bench.py`); 4 models compared; int8 export verified
- [x] VOICEVOX test: voice chosen, dictionary accents checked
- [x] Accent check on VOICEVOX audio with deliberate wrong accents (works for はし; あめ inconclusive)
- [x] Duration check for long vowels: built in Rust (2026-12-01, below). On synthetic audio it only helps a little; real recordings decide.
- [ ] **Your recordings** → final thresholds, go/no-go per check
- [x] Rust runtime for the scorer: the ONNX Runtime 1.17.1 that sherpa-onnx already links statically, called through its C API (`plugins/japanese/src/score/ort.rs`). No second runtime, no download.
- [x] Deleted the losing models (base, ReazonSpeech, fp32 large, Suzumatsu and Himari voices) and the Python venv (2026-12-01). Kept: the int8 scorer (now in `models/ja-scorer`), VOICEVOX test files, the No.7 reference clips for `record.py`, and the synthetic Kyoko takes for the bench.

### Phase 1 — plugin system + voice

- Plugin trait and hooks (above), `[plugins]` config, `emily plugins list`.
- `voicevox` TTS backend in `emily-tts`; Japanese everywhere uses No.7.
- Tutor plugin, first part: practice tool, ListenPolicy, card, content pack, activities without scoring.

### Phase 2 — scoring (built 2026-12-01)

Why it mattered: the first real lessons showed whisper writing short Japanese as English (い, う, え → "E."; し → "Sir."), so the model praised attempts it could not judge.

- [x] Scorer (`score/`): CTC Viterbi, competing mistakes, plus every kana of the same row and column for targets of 1–3 moras (い said as え). Strictness `gentle`/`normal`/`strict` = margin 7/5/3.
- [x] Drill (`drill.rs`) that runs without the model: repeat pass, then a recall pass (read the kana / say the word from English) that alone is recorded; one retry with a precise hint; "again", "slower", "skip", "I don't know"; mora map and set summary cards; shape hints for kana (`hints.rs`).
- [x] Attempt vs question (`heard.rs`) from transcript words and speech length; questions go to the model, whose note says where the drill is.
- [x] `tts.japanese_speed` (default 1.0), separate from `tts.speed`.
- [x] Rust scorer on the real model, synthetic takes (`bench_on_the_test_set`), strictness normal: Kyoko 21/26 caught, 1/55 false alarms; VOICEVOX No.7 21/26 caught, 3/55 (Python bench: 21/26, 4/55). The row/column check is for single kana only and "vowel too long" is not checked: both raised false alarms on right takes.
- [x] Durations and pitch (`score/length.rs`, `score/pitch.rs`), built 2026-12-01. Order of feedback: sound, then length, then pitch; one fix at a time.
  - **Mora timing** comes from the Viterbi alignment: a mora starts at its first token's frame and ends where the next starts (20 ms frames; the last mora is not timed, the model's last frame is a single spike). Only length moras are timed (second half of a long vowel, っ, ん), from 3 moras up, against the median mora of the attempt (first and last left out from 5 moras). Only "too short" is checked.
  - **Rule** (normal; gentle and stricter in `Strictness::limits`): a っ or ん under 0.3 of a typical mora is too short on its own; any length mora is also too short when the sound check half-suspects it (its "cut short" reading wins by more than 0.5 of the margin, i.e. 2.5) and it is below 0.8 of a typical mora (a long vowel: its mora plus the one before, over two typical moras, below 1.05). A long vowel is never judged on timing alone: the aligner puts a dropped vowel's token inside the next mora, so the raw duration of the vowel stayed normal (ratios 1.0 to 1.2 for both right and cut takes).
  - **Bench, sounds only to sounds+length** (`bench_on_the_test_set`, 26 mistakes, 55 right takes): normal: Kyoko 21/26 to 22/26, 1/55 false alarms both; No.7 21/26 to 23/26, 3/55 both. Gentle: Kyoko 20 to 21/26, 0/55; No.7 18/26 both, 2/55. Strict: Kyoko 21 to 22/26, 2/55; No.7 23/26 both, 4 to 5/55. Long vowels cut short: Kyoko 3/5 to 4/5, No.7 3/5 to 5/5. Dropped っ and ん were already caught by the sound check (9/9 on both voices at normal); the timing rule adds nothing there on synthetic audio. The long-vowel gain rests on 3 items, so it is thin evidence; the rule needs sound evidence so it stays quiet on right takes.
  - **Pitch**: YIN (16 kHz, 10 ms hop, 40 ms window, 70 to 500 Hz, gate at a tenth of the loudest frame) in about 2 ms for 3 s of audio (release; 0.3 ms for a one-word take). Steps are measured only where the expected pattern changes (low to high after the first mora, high to low at the downstep): a rise compares the whole moras; a drop compares the second half of the high mora (the peak, which VOICEVOX and real voices put at its end) with the second half of the low one. A step more than 1.0 st the wrong way (gentle 2.0, strict 0.5) is a fault. A rise into the last mora is not judged (a word said alone ends low; VOICEVOX's own two-mora low-high words do not rise), so two-mora low-high words have no verdict, nor do words ending in a devoiced mora (はし, かき). Only single-phrase words whose VOICEVOX mora count equals the scorer's are checked; the expected tones are computed once when the drill starts.
  - **Pitch bench** (`pitch_bench`, VOICEVOX No.7 アナウンス, 34 words, each with its right accent and a wrong one, normal strictness): right takes falsely flagged 0/25 for consonant-initial words, 2/9 for vowel-initial words (あめ, いのち said atamadaka: known limit, No.7 barely moves the pitch of a vowel-initial word alone); wrong takes caught 8/25 (8 of the 15 that could be measured; 19 takes had no verdict). The misses are takes whose wrong accent leaves a flat step instead of an opposite one (flat is not "clearly wrong"). Measured wrong takes that go the opposite way are caught reliably (steps of -3 to -12 st). **The 80% pass bar is not reached on synthetic audio**; the threshold stays conservative (few false alarms matter more than catches).
  - **Feedback**: a pitch-only miss says "Sounds right. Pitch: 「はし」 goes high, then low. Again: 「はし」." and paints the two moras of the step yellow. In the recall pass it counts as right in the spaced review (the sounds were right) and is named in the set summary and the practice note ("pitch to practise: …").
  - **Cost**: pitch adds under 1 ms per line; the whole line (sounds, length, pitch) takes about 250 ms on average in the bench, mostly the competing-mistake alignments.
- [ ] Tune margins on the user's recordings.
- [ ] Ship the model: host the int8 file (needs the user's OK to publish) and add `emily models download ja-scorer`. Until then it is copied by hand.

### Phase 3 — progress

- Weak-sound tracking, spaced review of missed words, daily session.
- Optional: send results to Nihongo Path.

## Risks

- **Whisper may "fix" your Japanese**, so a wrong word gets heard as right. That is why Understood is only one of four checks; the others use the expected text.
- **Pitch accent in fast, connected speech is hard.** Score it lightly.
- **Two onnxruntimes in one process** (sherpa static + VOICEVOX dynamic). Phase 0 checks this before any plugin code depends on it.
