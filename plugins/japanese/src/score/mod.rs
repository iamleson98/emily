//! Pronunciation scoring: how an attempt at a known Japanese target sounded.
//!
//! The model is `wav2vec2-large-xlsr-japanese-hiragana` (Apache-2.0), exported to int8 ONNX
//! (about 320 MB; `tools/pronounce-ja/export.py`), in `<models>/ja-scorer/`. It runs on the ONNX
//! Runtime Emily already has ([`ort`]), loads on first use (about a second) and unloads after
//! five idle minutes. The scoring itself is in [`ctc`].

pub mod ctc;
pub mod fluency;
pub mod length;
#[cfg(not(windows))]
mod ort;
pub mod pitch;
pub mod tune;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use emily_core::LazyModel;

pub use ctc::{Check, Fault, Verdict};
pub use pitch::PitchFault;
pub use tune::Tuning;

/// How picky each check is (from the strictness setting; tuned on the Phase 0 bench).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    /// A competing wrong sound must win by this much log likelihood.
    pub margin: f64,
    /// A っ or ん shorter than this share of the typical mora is too short on its own.
    pub len_ratio: f64,
    /// A length mora whose "cut short" reading wins by more than this share of `margin` ...
    pub len_combo_gain: f64,
    /// ... is also too short when a long vowel's two moras together measure below this
    /// (in typical moras, 1.0 = as long as the others)...
    pub len_combo_vowel: f64,
    /// ... or a っ or ん measures below this.
    pub len_combo_other: f64,
    /// A pitch step that goes this many semitones the wrong way is a fault.
    pub pitch_st: f64,
}

/// The folder of the model under the models directory.
pub const DIR: &str = "ja-scorer";
/// The model file in [`DIR`].
pub const MODEL_FILE: &str = "model.int8.onnx";
/// The vocabulary file in [`DIR`].
pub const VOCAB_FILE: &str = "vocab.json";
/// The blank token of the model.
const BLANK: &str = "[PAD]";
/// Unload after this long unused.
const IDLE: Duration = Duration::from_secs(300);
/// Threads for one attempt (an attempt takes well under 100 ms).
#[cfg(not(windows))]
const THREADS: i32 = 4;
/// Shortest audio worth scoring (0.2 s at 16 kHz).
const MIN_SAMPLES: usize = 3_200;

/// One reading the learner may have said, with the pitch to check when it is the taught one.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// The reading in kana.
    pub kana: &'a str,
    /// The word's expected high/low pattern, one per mora, when its pitch should be checked.
    pub tones: Option<&'a [bool]>,
}

/// Something that can check an attempt at a target (the real model, or a fake in tests).
pub trait Checker: Send + Sync {
    /// Check `audio` (16 kHz mono) as an attempt at each of `targets`, from one run of the model:
    /// one [`Check`] per target, in order. `None` = no scorer or no usable audio.
    fn check_each(&self, audio: &[f32], targets: &[Target<'_>]) -> Option<Vec<Check>>;

    /// Check `audio` as an attempt at `kana`. `tones` is the word's expected high/low pattern, one
    /// per mora, when its pitch should be checked.
    fn check(&self, audio: &[f32], kana: &str, tones: Option<&[bool]>) -> Option<Check> {
        self.check_each(audio, &[Target { kana, tones }])?.pop()
    }

    /// Check `audio` as an attempt at any one of `targets` (the taught reading, the voice's other
    /// one, the filler of a cloze): the model runs once, and [`best_of`] picks the check to judge by.
    fn check_any(&self, audio: &[f32], targets: &[Target<'_>], limits: &Limits) -> Option<Check> {
        best_of(self.check_each(audio, targets)?, limits)
    }

    /// Start loading the model in the background.
    fn prewarm(&self) {}
    /// Whether this checker can score at all (the model is installed).
    fn available(&self) -> bool;
}

/// The check to judge an attempt by when it may have been at any of several targets: the first
/// that is fine; else the first that was an attempt at its target at all, so the hint is about
/// the target the learner was going for; else the first.
pub fn best_of(checks: Vec<Check>, limits: &Limits) -> Option<Check> {
    let fine = checks
        .iter()
        .position(|check| check.verdict(limits) == Verdict::Fine);
    let tried = checks.iter().position(|check| !check.unrelated);
    checks.into_iter().nth(fine.or(tried).unwrap_or(0))
}

/// One check per target, from the frame probabilities of one run of the model.
fn check_targets(lp: &ctc::LogProbs, audio: &[f32], targets: &[Target<'_>]) -> Vec<Check> {
    targets
        .iter()
        .map(|target| {
            let mut check = ctc::check(lp, &ctc::to_hiragana(target.kana));
            check.pitch = target
                .tones
                .and_then(|tones| pitch::measure(audio, &check.spans, tones));
            check
        })
        .collect()
}

/// The loaded model.
struct Model {
    #[cfg(not(windows))]
    session: ort::Session,
    vocab: usize,
    blank: usize,
    kana: Vec<(char, usize)>,
}

impl Model {
    fn load(dir: &Path) -> Result<Self> {
        let vocab_text = std::fs::read_to_string(dir.join(VOCAB_FILE))
            .with_context(|| format!("reading {}", dir.join(VOCAB_FILE).display()))?;
        let vocab: std::collections::HashMap<String, usize> =
            serde_json::from_str(&vocab_text).context("bad vocab.json")?;
        let blank = *vocab.get(BLANK).context("vocab.json has no [PAD]")?;
        let size = vocab.values().max().map_or(0, |m| m + 1);
        let mut kana: Vec<(char, usize)> = vocab
            .iter()
            .filter_map(|(token, &id)| {
                let mut chars = token.chars();
                let c = chars.next()?;
                (chars.next().is_none() && (('ぁ'..='ゖ').contains(&c) || c == 'ー'))
                    .then_some((c, id))
            })
            .collect();
        kana.sort_unstable();
        #[cfg(not(windows))]
        {
            let started = std::time::Instant::now();
            let session =
                ort::Session::load(&dir.join(MODEL_FILE), THREADS, "input_values", "logits")?;
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Japanese scorer loaded"
            );
            Ok(Self {
                session,
                vocab: size,
                blank,
                kana,
            })
        }
        #[cfg(windows)]
        {
            // TODO(windows): sherpa-onnx links ONNX Runtime dynamically there; load it from the
            // DLL instead.
            let _ = (size, blank, kana);
            anyhow::bail!("pronunciation scoring is not built for Windows yet")
        }
    }

    #[cfg(not(windows))]
    fn logprobs(&self, audio: &[f32]) -> Result<ctc::LogProbs> {
        let mut x = normalise(audio);
        let (shape, logits) = self.session.run(&mut x)?;
        let vocab = shape.last().copied().unwrap_or(0);
        let vocab = usize::try_from(vocab).context("bad output shape")?;
        anyhow::ensure!(
            vocab == self.vocab,
            "the model has {vocab} outputs, vocab.json {}",
            self.vocab
        );
        Ok(ctc::LogProbs::from_logits(
            &logits, vocab, self.blank, &self.kana,
        ))
    }

    #[cfg(windows)]
    fn logprobs(&self, _audio: &[f32]) -> Result<ctc::LogProbs> {
        anyhow::bail!("pronunciation scoring is not built for Windows yet")
    }
}

/// Zero mean, unit variance (the model's preprocessing).
fn normalise(audio: &[f32]) -> Vec<f32> {
    let n = audio.len().max(1) as f64;
    let mean = audio.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
    let var = audio
        .iter()
        .map(|&x| (f64::from(x) - mean).powi(2))
        .sum::<f64>()
        / n;
    let scale = 1.0 / (var.sqrt() + 1e-7);
    audio
        .iter()
        .map(|&x| ((f64::from(x) - mean) * scale) as f32)
        .collect()
}

/// The pitch verdict for the log: `skipped`, `unmeasured`, or the steps in semitones
/// (expected direction positive) as `+2.1 -0.4`.
fn pitch_summary(check: &Check) -> String {
    match &check.pitch {
        None => "skipped".to_owned(),
        Some(p) => {
            let steps: Vec<String> = p.right_way().iter().map(|s| format!("{s:+.1}")).collect();
            if steps.is_empty() {
                "unmeasured".to_owned()
            } else {
                steps.join(" ")
            }
        }
    }
}

/// The real scorer: the model in `<models>/ja-scorer`, loaded lazily.
pub struct Scorer {
    dir: PathBuf,
    model: Arc<LazyModel<Model, anyhow::Error>>,
}

impl Scorer {
    /// The scorer for the models directory `models_dir` (nothing is loaded yet).
    pub fn new(models_dir: &Path) -> Self {
        let dir = models_dir.join(DIR);
        let load_dir = dir.clone();
        Self {
            dir,
            model: Arc::new(LazyModel::new("ja-scorer", IDLE, move || {
                Model::load(&load_dir)
            })),
        }
    }
}

impl Checker for Scorer {
    fn check_each(&self, audio: &[f32], targets: &[Target<'_>]) -> Option<Vec<Check>> {
        if !self.available()
            || audio.len() < MIN_SAMPLES
            || targets.iter().any(|t| ctc::to_hiragana(t.kana).is_empty())
        {
            return None;
        }
        let model = match self.model.get() {
            Ok(model) => model,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "the Japanese scorer did not load");
                return None;
            }
        };
        let started = std::time::Instant::now();
        let lp = match model.logprobs(audio) {
            Ok(lp) => lp,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "scoring failed");
                return None;
            }
        };
        let checks = check_targets(&lp, audio, targets);
        for (target, result) in targets.iter().zip(&checks) {
            tracing::info!(
                target = target.kana,
                heard = %result.heard,
                worst = result.moras.iter().map(|m| m.0).fold(0.0, f64::max),
                length_ratio = result.worst_ratio().map(|r| (r * 100.0).round() / 100.0),
                pitch = %pitch_summary(result),
                ms = started.elapsed().as_millis() as u64,
                "attempt scored"
            );
        }
        Some(checks)
    }

    fn prewarm(&self) {
        if self.available() {
            self.model.prewarm();
        }
    }

    fn available(&self) -> bool {
        !cfg!(windows) && self.dir.join(MODEL_FILE).is_file() && self.dir.join(VOCAB_FILE).is_file()
    }
}

/// A checker for tests: says the learner said whatever [`fake::Fake::say`] set last.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::Mutex;

    use super::{Check, Checker, Target, ctc};

    /// The fake checker.
    #[derive(Default)]
    pub struct Fake {
        /// `None` = not installed.
        pub said: Mutex<Option<String>>,
        /// The pitch steps (semitones, one per mora boundary) the learner is heard with; used
        /// when the item has expected tones.
        pub pitch: Mutex<Option<Vec<Option<f32>>>>,
        /// Rivals set by hand: (target kana, the kana said instead, its gain over the target),
        /// for the attempts whose target is that kana.
        pub near: Mutex<Vec<(String, String, f64)>>,
    }

    impl Fake {
        /// Installed, and the next attempts sound like `kana`.
        pub fn saying(kana: &str) -> Self {
            Self {
                said: Mutex::new(Some(kana.to_owned())),
                pitch: Mutex::new(None),
                near: Mutex::new(Vec::new()),
            }
        }

        /// The next attempts sound like `kana`.
        pub fn say(&self, kana: &str) {
            *self.said.lock().unwrap() = Some(kana.to_owned());
        }

        /// Attempts at `target` have one rival `rival` that wins by `gain` over it (borderline
        /// takes, in the raw check as the scorer would give it).
        pub fn near(&self, target: &str, rival: &str, gain: f64) {
            let mut near = self.near.lock().unwrap();
            near.retain(|(t, _, _)| t != target);
            near.push((target.to_owned(), rival.to_owned(), gain));
        }

        /// The next attempts have these pitch steps (one per mora boundary).
        pub fn sound_pitch(&self, steps: &[Option<f32>]) {
            *self.pitch.lock().unwrap() = Some(steps.to_vec());
        }

        /// What an attempt at `kana` sounds like, as the scorer would give it.
        fn one(&self, kana: &str, tones: Option<&[bool]>) -> Option<Check> {
            let said = self.said.lock().unwrap().clone()?;
            let mut check = ctc::check(&ctc::tests::speaking(&said), &ctc::to_hiragana(kana));
            let near = self.near.lock().unwrap().clone();
            if let Some((_, rival, gain)) = near
                .iter()
                .find(|(t, _, _)| *t == crate::romaji::hiragana(kana))
            {
                check.rivals = vec![(0, rival.clone(), *gain)];
                check.moras[0] = if *gain > 0.0 {
                    (*gain, Some(super::Fault::Sound(rival.clone())))
                } else {
                    (0.0, None)
                };
                check.unrelated = false;
            }
            let heard = self.pitch.lock().unwrap().clone();
            if let (Some(tones), Some(steps)) = (tones, heard) {
                check.pitch = Some(super::pitch::Pitch {
                    tones: tones.to_vec(),
                    steps,
                });
            }
            Some(check)
        }
    }

    impl Checker for Fake {
        fn check_each(&self, _audio: &[f32], targets: &[Target<'_>]) -> Option<Vec<Check>> {
            targets.iter().map(|t| self.one(t.kana, t.tones)).collect()
        }
        fn available(&self) -> bool {
            self.said.lock().unwrap().is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_normalised() {
        let x = normalise(&[1.0, 3.0, 1.0, 3.0]);
        assert!(
            (x[0] + 1.0).abs() < 1e-4 && (x[1] - 1.0).abs() < 1e-4,
            "{x:?}"
        );
    }

    #[test]
    fn without_the_model_nothing_is_scored() {
        let dir = tempfile::tempdir().unwrap();
        let scorer = Scorer::new(dir.path());
        assert!(!scorer.available());
        assert_eq!(scorer.check(&[0.1; 16_000], "あ", None), None);
    }

    fn target(kana: &str) -> Target<'_> {
        Target { kana, tones: None }
    }

    #[test]
    fn one_run_gives_a_check_per_target_the_same_as_checking_each_alone() {
        let lp = ctc::tests::speaking("りんご");
        let targets = [target("りんご"), target("わたしはりんごをたべます")];
        let checks = check_targets(&lp, &[], &targets);
        assert_eq!(checks.len(), 2);
        for (target, check) in targets.iter().zip(&checks) {
            assert_eq!(*check, ctc::check(&lp, &ctc::to_hiragana(target.kana)));
        }
    }

    #[test]
    fn the_best_check_is_the_fine_one_else_the_one_that_was_an_attempt() {
        let limits = crate::config::Strictness::Normal.limits();
        let filler = || target("りんご");
        let whole = || target("わたしはりんごをたべます");
        // The filler said alone, or the whole sentence: whichever way round the targets are.
        let said_filler = ctc::tests::speaking("りんご");
        for targets in [[filler(), whole()], [whole(), filler()]] {
            let best = best_of(check_targets(&said_filler, &[], &targets), &limits).unwrap();
            assert_eq!(best.target, "りんご");
        }
        // The whole sentence said: it is the fine one, and so is the filler heard inside it.
        let said_whole = ctc::tests::speaking("わたしはりんごをたべます");
        let best = best_of(
            check_targets(&said_whole, &[], &[whole(), filler()]),
            &limits,
        );
        assert_eq!(best.unwrap().target, "わたしはりんごをたべます");
        // A wrong filler is not fine for either; the hint is about the filler it was an attempt at.
        let wrong = ctc::tests::speaking("りんぐ");
        let best = best_of(check_targets(&wrong, &[], &[whole(), filler()]), &limits).unwrap();
        assert_eq!(best.target, "りんご");
        assert_ne!(best.verdict(&limits), Verdict::Fine);
        assert_eq!(best_of(Vec::new(), &limits), None);
    }

    /// Needs the model in `~/Library/Application Support/emily/models/ja-scorer` and a WAV of
    /// a Japanese word: `JA_SCORER_WAV=path JA_SCORER_KANA=かな cargo test -p emily-japanese
    /// --release -- --ignored real_model --nocapture`. Never point it at private recordings in
    /// committed code.
    #[test]
    #[ignore = "needs the scoring model and a WAV"]
    fn real_model_scores_a_wav() {
        let home = std::env::var("HOME").unwrap();
        let models = Path::new(&home).join("Library/Application Support/emily/models");
        let wav = std::env::var("JA_SCORER_WAV").unwrap();
        let kana = std::env::var("JA_SCORER_KANA").unwrap();
        let audio = read_wav_16k(Path::new(&wav));
        let scorer = Scorer::new(&models);
        assert!(scorer.available());
        let result = scorer.check(&audio, &kana, None).unwrap();
        println!("{kana}: heard {} moras {:?}", result.heard, result.moras);
    }

    /// The Phase 0 bench on synthetic voices, through the Rust scorer: how many deliberate
    /// mistakes (sounds and length) are caught and how many right takes raise a false alarm,
    /// per strictness. Run with `JA_BENCH_AUDIO=~/Library/Caches/emily-phase0/kyoko cargo test
    /// -p emily-japanese --release -- --ignored bench_on_the_test_set --nocapture`. Set
    /// `JA_BENCH_DUMP=1` to list the length ratios of every item. Synthetic audio only.
    #[test]
    #[ignore = "needs the scoring model and the Phase 0 synthetic audio"]
    fn bench_on_the_test_set() {
        use crate::config::Strictness;
        let home = std::env::var("HOME").unwrap();
        let models = Path::new(&home).join("Library/Application Support/emily/models");
        let audio = PathBuf::from(std::env::var("JA_BENCH_AUDIO").unwrap());
        let dump = std::env::var("JA_BENCH_DUMP").is_ok();
        let set = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/pronounce-ja/testset.psv"),
        )
        .unwrap();
        let rows: Vec<Vec<&str>> = set
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.split('|').collect())
            .collect();
        let kana_of = |id: &str| rows.iter().find(|r| r[0] == id).map(|r| r[5]).unwrap();
        let scorer = Scorer::new(&models);
        assert!(scorer.available());
        // (id, error type or "ok", check)
        let mut takes: Vec<(&str, &str, Check)> = Vec::new();
        let started = std::time::Instant::now();
        for row in &rows {
            let (id, kind, reference, err) = (row[0], row[1], row[2], row[3]);
            let path = audio.join(format!("{id}.wav"));
            if !path.exists() || err == "accent" {
                continue;
            }
            let target = if kind == "err" {
                kana_of(reference)
            } else {
                row[5]
            };
            let result = scorer.check(&read_wav_16k(&path), target, None).unwrap();
            if dump {
                let ratios: Vec<String> = result
                    .lengths
                    .iter()
                    .enumerate()
                    .filter_map(|(i, m)| {
                        let m = m.as_ref()?;
                        let kind = match m.fault {
                            Fault::TooShort => 'V',
                            Fault::MissingPause => 'G',
                            _ => 'N',
                        };
                        Some(format!(
                            "{i}{kind}:{:.2}({:.1})",
                            m.ratio, result.moras[i].0
                        ))
                    })
                    .collect();
                println!(
                    "  dump {id} {} {target} {}",
                    if kind == "ok" { "ok" } else { err },
                    ratios.join(" ")
                );
            }
            takes.push((id, if kind == "ok" { "ok" } else { err }, result));
        }
        let oks = takes.iter().filter(|t| t.1 == "ok").count();
        println!(
            "{oks} right takes, {} mistakes, scored in {:?}",
            takes.len() - oks,
            started.elapsed()
        );
        let types = [
            "long_short",
            "geminate_drop",
            "n_drop",
            "geminate_add",
            "long_add",
            "sound",
            "word",
        ];
        for strictness in [Strictness::Gentle, Strictness::Normal, Strictness::Strict] {
            let limits = strictness.limits();
            // Sounds alone: the margin of the old scorer.
            let sounds_only = |t: &Check| t.worst(limits.margin).is_some();
            let with_length = |t: &Check| !matches!(t.verdict(&limits), Verdict::Fine);
            for (name, flag) in [
                ("sounds only", &sounds_only as &dyn Fn(&Check) -> bool),
                ("sounds+length", &with_length),
            ] {
                let caught = takes.iter().filter(|t| t.1 != "ok" && flag(&t.2)).count();
                let alarms: Vec<&str> = takes
                    .iter()
                    .filter(|t| t.1 == "ok" && flag(&t.2))
                    .map(|t| t.0)
                    .collect();
                let per_type: Vec<String> = types
                    .iter()
                    .map(|ty| {
                        let all = takes.iter().filter(|t| t.1 == *ty).count();
                        let hit = takes.iter().filter(|t| t.1 == *ty && flag(&t.2)).count();
                        format!("{ty} {hit}/{all}")
                    })
                    .collect();
                println!(
                    "{strictness:?} {name}: caught {caught}/{} false alarms {}/{oks} {alarms:?} | {}",
                    takes.len() - oks,
                    alarms.len(),
                    per_type.join(", ")
                );
            }
        }
        // Sounds alone at plain margins, to see what a margin (or a per-pair extra) would cost.
        for margin in [5.0, 10.0, 15.0] {
            let caught = takes
                .iter()
                .filter(|t| t.1 != "ok" && t.2.worst(margin).is_some())
                .count();
            let alarms = takes
                .iter()
                .filter(|t| t.1 == "ok" && t.2.worst(margin).is_some())
                .count();
            println!(
                "margin {margin}: sounds caught {caught}/{} false alarms {alarms}/{oks}",
                takes.len() - oks
            );
        }
        let limits = Strictness::Normal.limits();
        for (id, ty, check) in &takes {
            let verdict = check.verdict(&limits);
            if (*ty == "ok") != matches!(verdict, Verdict::Fine) {
                println!("  {id} {ty}: {verdict:?}");
            }
        }
    }

    /// The pitch bench on a synthetic voice: VOICEVOX (`[plugins.japanese]` default voice, No.7
    /// アナウンス) says words with the right accent and with a wrong one (`set_accent`), and the
    /// pitch check judges both against the right pattern. Reports, per strictness, the right
    /// takes falsely flagged and the wrong takes caught (vowel-initial words apart: No.7 barely
    /// moves the pitch of those when it says them alone). Needs the scoring model and the
    /// VOICEVOX install. Writes the takes as WAVs under `JA_BENCH_OUT` when set (use the
    /// scratchpad). `cargo test -p emily-japanese --release -- --ignored pitch_bench --nocapture`.
    #[test]
    #[ignore = "needs the scoring model and VOICEVOX"]
    fn pitch_bench() {
        use crate::config::Strictness;
        use crate::reading::tones;
        use emily_tts::voicevox::{self, VoiceStyle};

        // (reading, downstep mora; 0 = flat)
        const WORDS: [(&str, usize); 36] = [
            ("あめ", 1),
            ("あめ", 0),
            ("はし", 1),
            ("はし", 0),
            ("かき", 0),
            ("かき", 1),
            ("にほん", 2),
            ("きて", 1),
            ("きって", 0),
            ("おばさん", 0),
            ("おばあさん", 2),
            ("びーる", 1),
            ("びる", 1),
            ("びょういん", 0),
            ("びよういん", 2),
            ("さくら", 0),
            ("ともだち", 0),
            ("あたま", 3),
            ("こころ", 2),
            ("おとこ", 3),
            ("いのち", 1),
            ("せんせい", 3),
            ("にほんご", 0),
            ("たまご", 2),
            ("くるま", 0),
            ("かばん", 0),
            ("えき", 1),
            ("みず", 0),
            ("さかな", 0),
            ("ねこ", 1),
            ("いぬ", 2),
            ("やま", 2),
            ("かわ", 2),
            ("なまえ", 3),
            ("さむい", 3),
            ("ことば", 3),
        ];
        let home = std::env::var("HOME").unwrap();
        let models = Path::new(&home).join("Library/Application Support/emily/models");
        let out = std::env::var("JA_BENCH_OUT").ok().map(PathBuf::from);
        let engine = voicevox::shared(&models, &VoiceStyle::parse("No.7/アナウンス"));
        let engine = engine.get().unwrap();
        let scorer = Scorer::new(&models);
        assert!(scorer.available());
        let mut takes: Vec<Take> = Vec::new();
        let mut pitch_ms = Vec::new();
        for (kana, accent) in WORDS {
            let mut phrases = engine.analyze(kana).unwrap();
            if phrases.len() != 1 {
                println!("  skipped {kana}: {} accent phrases", phrases.len());
                continue;
            }
            let n = phrases[0].moras.len();
            let right = if accent == 0 { n } else { accent.min(n) };
            // The wrong accent: flat becomes "high on the first", anything else becomes flat;
            // a word that is flat by its length (two moras) and low-high becomes high-low.
            let wrong = if right == n { 1 } else { n };
            let expected = tones(n, right);
            for (label, set) in [("right", right), ("wrong", wrong)] {
                phrases[0].set_accent(set);
                let speech = engine.synthesize_phrases(&phrases, 1.0).unwrap();
                let audio = resample_16k(&speech.samples, speech.sample_rate);
                if let Some(dir) = &out {
                    std::fs::create_dir_all(dir).unwrap();
                    write_wav_16k(&dir.join(format!("{kana}-a{accent}-{label}.wav")), &audio);
                }
                let result = scorer.check(&audio, kana, Some(&expected)).unwrap();
                let started = std::time::Instant::now();
                let _ = pitch::measure(&audio, &result.spans, &expected);
                pitch_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                let vowel_first = "あいうえお".contains(kana.chars().next().unwrap());
                if std::env::var("JA_BENCH_DUMP").is_ok() {
                    let steps = result.pitch.as_ref().map(pitch::Pitch::right_way);
                    println!(
                        "  {kana} a{accent} {label} {:?} steps {steps:.1?}",
                        result.spans
                    );
                }
                takes.push(Take {
                    word: format!("{kana}({accent})"),
                    vowel_first,
                    right: label == "right",
                    pitch: result.pitch,
                });
            }
        }
        for strictness in [Strictness::Gentle, Strictness::Normal, Strictness::Strict] {
            let limit = strictness.limits().pitch_st;
            for (name, vowel_first) in [("consonant-initial", false), ("vowel-initial", true)] {
                let group: Vec<_> = takes
                    .iter()
                    .filter(|t| t.vowel_first == vowel_first)
                    .collect();
                let flagged = |t: &&&Take| t.pitch.as_ref().and_then(|p| p.fault(limit)).is_some();
                let (rights, wrongs): (Vec<_>, Vec<_>) =
                    group.iter().copied().partition(|t| t.right);
                let alarms: Vec<&str> = rights
                    .iter()
                    .filter(|t| flagged(t))
                    .map(|t| t.word.as_str())
                    .collect();
                let missed: Vec<&str> = wrongs
                    .iter()
                    .filter(|t| !flagged(t))
                    .map(|t| t.word.as_str())
                    .collect();
                let unmeasured = group.iter().filter(|t| t.pitch.is_none()).count();
                let measured = wrongs.iter().filter(|t| t.pitch.is_some()).count();
                println!(
                    "{strictness:?} {name} (limit {limit} st): right takes flagged {}/{} {alarms:?}; wrong takes caught {}/{} (of {measured} measured) missed {missed:?}; unmeasured {unmeasured}",
                    alarms.len(),
                    rights.len(),
                    wrongs.len() - missed.len(),
                    wrongs.len(),
                );
            }
        }
        pitch_ms.sort_by(f64::total_cmp);
        println!(
            "pitch measure over {} takes: median {:.1} ms, max {:.1} ms",
            pitch_ms.len(),
            pitch_ms[pitch_ms.len() / 2],
            pitch_ms[pitch_ms.len() - 1]
        );
    }

    /// One synthesised take of the pitch bench.
    struct Take {
        word: String,
        vowel_first: bool,
        right: bool,
        pitch: Option<pitch::Pitch>,
    }

    /// Linear resampling to 16 kHz (test helper).
    fn resample_16k(samples: &[f32], rate: u32) -> Vec<f32> {
        if rate == 16_000 {
            return samples.to_vec();
        }
        let step = f64::from(rate) / 16_000.0;
        (0..(samples.len() as f64 / step) as usize)
            .map(|i| {
                let pos = i as f64 * step;
                let (a, frac) = (pos as usize, (pos.fract()) as f32);
                let next = samples.get(a + 1).copied().unwrap_or(samples[a]);
                samples[a] * (1.0 - frac) + next * frac
            })
            .collect()
    }

    /// 16-bit mono 16 kHz WAV writer (test helper).
    fn write_wav_16k(path: &Path, audio: &[f32]) {
        let data: Vec<u8> = audio
            .iter()
            .flat_map(|&s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())
            .collect();
        let mut bytes = Vec::with_capacity(44 + data.len());
        bytes.extend(b"RIFF");
        bytes.extend((36 + data.len() as u32).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(16_000u32.to_le_bytes());
        bytes.extend(32_000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        std::fs::write(path, bytes).unwrap();
    }

    /// 16-bit or float mono 16 kHz WAV, the plain way (test helper).
    fn read_wav_16k(path: &Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let mut i = 12;
        let (mut format, mut bits) = (1u16, 16u16);
        while i + 8 <= bytes.len() {
            let id = &bytes[i..i + 4];
            let len = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()) as usize;
            let body = &bytes[i + 8..(i + 8 + len).min(bytes.len())];
            if id == b"fmt " {
                format = u16::from_le_bytes([body[0], body[1]]);
                bits = u16::from_le_bytes([body[14], body[15]]);
                assert_eq!(u32::from_le_bytes(body[4..8].try_into().unwrap()), 16_000);
            } else if id == b"data" {
                return match (format, bits) {
                    (3, 32) => body
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect(),
                    _ => body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
                        .collect(),
                };
            }
            i += 8 + len + (len & 1);
        }
        panic!("no data chunk");
    }
}
