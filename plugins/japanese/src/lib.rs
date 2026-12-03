//! Emily's Japanese tutor: a plugin that teaches a complete beginner spoken Japanese.
//!
//! The model plans the lessons and writes the items (words, kanji, grammar: cards of text,
//! reading and meaning); this plugin supplies what it cannot do from a transcript: it checks each
//! reading against the voice's dictionary ([`items`]), keeps the items in a deck, schedules the
//! reviews ([`srs`]), runs the drills with no model in the loop ([`engine`]), listens to how each
//! sound was said ([`score`], [`grading`]) and tells Emily how to listen while practising. The
//! kana are the one thing the plugin teaches by itself ([`kana`], [`curriculum`]).
//!
//! Everything goes through one tool, [`JapaneseTool`] (`japanese`): `start` returns the teaching
//! rules and the learner profile and switches practice on (kana lessons and the review start a
//! drill at once), `drill` runs the cards the model wrote, `show` puts a word on the card,
//! `result` records an attempt made by hand, `stop` switches practice off. The tool and the
//! [`JapanesePlugin`] share one [`Shared`] state, so the listening policy and the note for the
//! model always match what the tool did.
//!
//! With the scoring model installed (`<models>/ja-scorer`, see [`score`]) a drill runs by
//! itself: the plugin claims the learner's attempts and drill commands ([`heard`]), grades each
//! attempt from the audio (English answers from the transcript), says what to fix, and records
//! the recall pass. Questions still go to the model, which the note keeps up to date.
//!
//! Settings are in `[plugins.japanese]` (see [`Config`]). Without VOICEVOX installed the tutor
//! still works: nothing confirms a reading then, so such items are practised but not recorded,
//! and no pitch is shown.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod config;
mod curriculum;
mod engine;
mod grading;
pub mod heard;
mod items;
mod kana;
mod profile;
mod reading;
mod romaji;
mod saved;
pub mod score;
mod session;
mod srs;
mod store;
mod tool;
mod voicecheck;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use chrono::Local;
use emily_agent::Tool;
use emily_plugin::{
    CardSink, ListenPolicy, Manifest, Plugin, PluginContext, Setting, SettingKind, Status,
    TurnInput, TurnReply, Unit,
};
use emily_tts::voicevox::VoiceStyle;
use futures::future::BoxFuture;

pub use config::{Config, Strictness};
pub use reading::{Analyzer, VoicevoxAnalyzer};
pub use tool::{JapaneseTool, TEACHING_RULES};

use score::{Checker, Scorer};
use session::Shared;
use srs::Progress;

/// What the tutor tells the app about itself: the Settings window is drawn from this. The
/// limits are the ones [`Config::from_value`] checks.
pub const MANIFEST: Manifest = Manifest {
    id: "japanese",
    title: "Japanese tutor",
    blurb: "Practise Japanese words with their reading and pitch accent.",
    enabled_by_default: true,
    settings: &[
        Setting {
            key: "new_per_day",
            label: "New words per day",
            description: "How many new words a day's practice adds.",
            kind: SettingKind::Number {
                min: config::NEW_PER_DAY.0,
                max: config::NEW_PER_DAY.1,
                step: 1,
                default: 5,
                unit: Unit::Plain,
            },
        },
        Setting {
            key: "pause_ms",
            label: "Pause that ends my turn",
            description: "How long you may be quiet while practising before I answer.",
            kind: SettingKind::Number {
                min: config::PAUSE_MS.0,
                max: config::PAUSE_MS.1,
                step: 100,
                default: 1200,
                unit: Unit::Millis,
            },
        },
        Setting {
            key: "strictness",
            label: "Pronunciation strictness",
            description: "How sure I must be before I correct a sound.",
            kind: SettingKind::Choice {
                options: &[
                    ("gentle", "Gentle"),
                    ("normal", "Normal"),
                    ("strict", "Strict"),
                ],
                default: "normal",
            },
        },
    ],
};

/// The tutor's status lines: whether pronunciation scoring is installed in `models_dir`.
pub fn status(models_dir: &Path) -> Vec<Status> {
    let dir = models_dir.join(score::DIR);
    let installed = !cfg!(windows)
        && dir.join(score::MODEL_FILE).is_file()
        && dir.join(score::VOCAB_FILE).is_file();
    let (value, description) = if installed {
        (
            "On",
            "I listen to how you say each sound, not only to the words.",
        )
    } else {
        (
            "Off",
            "Not installed — I'll grade from the transcript only.",
        )
    };
    vec![Status {
        label: "Pronunciation scoring".into(),
        on: installed,
        value: value.into(),
        description: description.into(),
    }]
}

/// The Japanese tutor plugin.
pub struct JapanesePlugin {
    shared: Arc<Shared>,
}

impl JapanesePlugin {
    /// Build the tutor from its context: parse `[plugins.japanese]` and open the progress file
    /// in the plugin's data folder. Nothing heavy happens here: the kana table and VOICEVOX load
    /// the first time they are needed.
    pub fn new(context: PluginContext) -> Result<Self> {
        let config = Config::from_value(context.config)?;
        let scorer = Scorer::new(&context.models_dir);
        if !scorer.available() {
            tracing::info!(
                "Japanese scoring model not installed: attempts are judged by the model"
            );
        }
        let analyzer =
            VoicevoxAnalyzer::new(context.models_dir, VoiceStyle::parse(config.voice_spec()));
        Ok(Self::from_parts(
            config,
            context.data_dir.join("progress.json"),
            context.ui,
            Arc::new(analyzer),
            Arc::new(scorer),
            || Local::now().date_naive(),
        ))
    }

    /// The tutor with its parts given, so tests can use a fake analyzer and a fixed date.
    pub(crate) fn from_parts(
        config: Config,
        progress_path: PathBuf,
        ui: CardSink,
        analyzer: Arc<dyn Analyzer>,
        checker: Arc<dyn Checker>,
        today: impl Fn() -> chrono::NaiveDate + Send + Sync + 'static,
    ) -> Self {
        let saved_path = progress_path.with_file_name("drill.json");
        let profile_path = progress_path.with_file_name("profile.json");
        let tuning_path = progress_path.with_file_name("tuning.json");
        let deck_path = progress_path.with_file_name("deck.json");
        let shared = Shared::new(
            config,
            kana::table(),
            Progress::load(&progress_path),
            analyzer,
            checker,
            ui,
            today,
        )
        .keeping_deck_at(deck_path)
        .keeping_drill_at(saved_path)
        .keeping_profile_at(profile_path)
        .keeping_tuning_at(tuning_path);
        Self {
            shared: Arc::new(shared),
        }
    }

    /// The state shared with the tool (tests).
    #[cfg(test)]
    pub(crate) fn shared(&self) -> &Shared {
        &self.shared
    }
}

impl Plugin for JapanesePlugin {
    fn id(&self) -> &'static str {
        "japanese"
    }

    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(JapaneseTool(Arc::clone(&self.shared)))]
    }

    /// Attempts and drill commands while a drill runs.
    fn claims(&self, turn: &TurnInput) -> bool {
        self.shared.claims(turn)
    }

    /// Grade the attempt (off the async threads: the scorer may load) and say what is next.
    fn answer(&self, turn: TurnInput) -> BoxFuture<'_, TurnReply> {
        let shared = Arc::clone(&self.shared);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || shared.answer(&turn))
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "the Japanese drill failed");
                    TurnReply::default()
                })
        })
    }

    /// Look at a short turn the drill did not claim, so the model can judge single sounds.
    fn hear(&self, turn: &TurnInput) {
        self.shared.hear(turn);
    }

    /// The user carried on before the reply was heard: undo the last answered turn.
    fn turn_taken_back(&self) {
        self.shared.take_back_turn();
    }

    /// English and Japanese, and a longer pause, while practice is on.
    fn listen_policy(&self) -> Option<ListenPolicy> {
        self.shared.listen_policy()
    }

    /// Where the practice stands, while it is on.
    fn note(&self) -> Option<String> {
        self.shared.note()
    }

    /// Short single-sound answers: the pause that ends the turn can be short.
    fn expects_short_answer(&self) -> bool {
        self.shared.expects_short_answer()
    }

    /// The sentences a drill says over and over, ready ahead of time.
    fn fixed_speech(&self) -> Vec<String> {
        self.shared.fixed_speech()
    }

    /// "You have 7 Japanese reviews waiting": at least five due and none practised today.
    fn check_in(&self) -> Option<emily_plugin::CheckIn> {
        self.shared.check_in()
    }

    /// A conversation that ends takes practice with it, but a drill that was running is kept
    /// for the next lesson the same day.
    fn session_ended(&self) {
        self.shared.end_session();
        self.shared.ui.show(None);
    }
}

#[cfg(test)]
mod tests {
    use emily_plugin::PluginSet;

    use super::*;

    fn context(config: &str, dir: &std::path::Path) -> PluginContext {
        PluginContext {
            config: toml::from_str(config).unwrap(),
            data_dir: dir.to_path_buf(),
            models_dir: dir.join("models"),
            ui: CardSink::none(),
        }
    }

    #[test]
    fn the_plugin_builds_from_its_context_and_offers_one_tool() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = JapanesePlugin::new(context("", dir.path())).unwrap();
        assert_eq!(plugin.id(), "japanese");
        let set = PluginSet::new(vec![Arc::new(plugin)]);
        let names: Vec<String> = set.tools().iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["japanese"]);
        assert_eq!(set.listen_policy(), ListenPolicy::default());
        assert!(set.listen_policy().vocabulary.is_empty());
        assert!(set.notes().is_empty());
    }

    #[test]
    fn bad_settings_stop_the_build_with_a_clear_message() {
        let dir = tempfile::tempdir().unwrap();
        let error = JapanesePlugin::new(context("new_per_day = 99", dir.path()))
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("new_per_day must be between 1 and 20"));
        let error = JapanesePlugin::new(context("volume = 3", dir.path()))
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("volume"));
    }

    #[tokio::test]
    async fn without_the_scoring_model_nothing_is_graded_by_ear() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = JapanesePlugin::new(context("", dir.path())).unwrap();
        plugin.shared().start(session::Focus::Kana, None, None);
        let policy = plugin.listen_policy().unwrap();
        assert_eq!(policy.audio_graded, None, "the audio is not the answer");
        for term in [
            "Kanji",
            "Hiragana",
            "Katakana",
            "kana",
            "dakuten",
            "handakuten",
            "romaji",
        ] {
            assert!(policy.vocabulary.iter().any(|t| t == term), "{term}");
        }
        let turn = emily_plugin::TurnInput {
            text: "あ".into(),
            language: Some("ja".into()),
            confidence: Some(0.9),
            audio: Arc::from(vec![0.0; 8_000]),
        };
        // The drill still runs, on the learner's word: it claims the turn and shows the answer.
        assert!(plugin.claims(&turn));
        let spoken = plugin.answer(turn).await.speech;
        assert!(spoken.contains("I can't check repeats by ear"), "{spoken}");
    }

    /// Needs the Phase 0 download in `~/Library/Caches/emily-phase0/voicevox` (macOS arm64).
    /// Run with `cargo test -p emily-japanese --release -- --ignored --nocapture`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "needs the Phase 0 VOICEVOX download"]
    fn real_voicevox_says_ame_is_high_low() {
        use std::os::unix::fs::symlink;
        let home = std::env::var("HOME").unwrap();
        let src = std::path::Path::new(&home).join("Library/Caches/emily-phase0/voicevox");
        let models = tempfile::tempdir().unwrap();
        let install = emily_tts::voicevox::install::dir(models.path());
        let link = |from: std::path::PathBuf, to: std::path::PathBuf| {
            assert!(from.exists(), "{} missing", from.display());
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            symlink(from, to).unwrap();
        };
        link(
            src.join("voicevox_core-osx-arm64-0.17.1/lib/libvoicevox_core.dylib"),
            install.join("lib/libvoicevox_core.dylib"),
        );
        link(
            src.join(
                "voicevox_onnxruntime-osx-arm64-1.17.3/lib/libvoicevox_onnxruntime.1.17.3.dylib",
            ),
            install.join("lib/libvoicevox_onnxruntime.1.17.3.dylib"),
        );
        link(
            src.join("open_jtalk_dic_utf_8-1.11"),
            install.join("dict/open_jtalk_dic_utf_8-1.11"),
        );
        link(src.join("models/6.vvm"), install.join("voices/6.vvm"));

        let analyzer = VoicevoxAnalyzer::new(
            models.path().to_path_buf(),
            VoiceStyle::parse("No.7/アナウンス"),
        );
        let reading = reading::read("雨", Some(&analyzer));
        assert_eq!(reading.kana, "あめ");
        assert_eq!(reading.romaji.as_deref(), Some("ame"));
        assert_eq!(reading.pitch().as_deref(), Some("high-low (A-me)"));
        assert_eq!(reading.credit.as_deref(), Some("VOICEVOX:No.7"));
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;
    use emily_plugin::Value;

    fn parse(text: &str) -> Result<Config> {
        Config::from_value(toml::from_str::<toml::Value>(text).unwrap())
    }

    fn setting(key: &str) -> &'static Setting {
        MANIFEST.setting(key).unwrap()
    }

    #[test]
    fn the_manifest_defaults_are_the_configs_defaults() {
        let config = Config::default();
        assert_eq!(
            setting("new_per_day").default_value(),
            Value::Number(config.new_per_day.into())
        );
        assert_eq!(
            setting("pause_ms").default_value(),
            Value::Number(config.pause_ms.into())
        );
        assert_eq!(
            setting("strictness").default_value(),
            Value::Choice("normal".into())
        );
        assert_eq!(config.strictness, config::Strictness::Normal);
    }

    #[test]
    fn the_manifest_limits_are_the_configs_limits() {
        for key in ["new_per_day", "pause_ms"] {
            let SettingKind::Number { min, max, .. } = setting(key).kind else {
                panic!("{key} is a number");
            };
            for ok in [min, max] {
                assert!(parse(&format!("{key} = {ok}")).is_ok(), "{key} = {ok}");
            }
            for bad in [min - 1, max + 1] {
                assert!(parse(&format!("{key} = {bad}")).is_err(), "{key} = {bad}");
            }
        }
    }

    #[test]
    fn every_choice_word_is_accepted_by_the_config() {
        let SettingKind::Choice { options, .. } = setting("strictness").kind else {
            panic!("strictness is a choice");
        };
        for (word, _) in options {
            assert!(parse(&format!("strictness = \"{word}\"")).is_ok(), "{word}");
        }
    }

    #[test]
    fn the_scoring_status_follows_the_model_files() {
        let models = tempfile::tempdir().unwrap();
        assert!(!status(models.path())[0].on);
        let dir = models.path().join(score::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(score::MODEL_FILE), "x").unwrap();
        std::fs::write(dir.join(score::VOCAB_FILE), "{}").unwrap();
        let lines = status(models.path());
        assert_eq!(lines[0].on, !cfg!(windows));
    }
}
