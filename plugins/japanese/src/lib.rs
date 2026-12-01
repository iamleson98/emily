//! Emily's Japanese tutor (part 1): a plugin that teaches a complete beginner spoken Japanese.
//!
//! The model leads the lesson from the transcripts; this plugin supplies what it cannot know:
//! a beginner path of words and kana from the Nihongo Path content pack, the reading and pitch
//! accent of any text (VOICEVOX's dictionary), cards, spaced-repetition progress, and how Emily
//! listens while practising.
//!
//! Everything goes through one tool, [`JapaneseTool`] (`japanese`): `start` returns the teaching
//! rules and today's items and switches practice on, `show` puts a word on the card, `lookup`
//! searches the pack, `result` records an attempt, `stop` switches practice off. The tool and
//! the [`JapanesePlugin`] share one [`Shared`] state, so the listening policy and the note for
//! the model always match what the tool did.
//!
//! Part 2: with the scoring model installed (`<models>/ja-scorer`, see [`score`]), `start`
//! begins a [`drill`] that runs by itself. The plugin claims the learner's attempts and drill
//! commands ([`heard`]), grades each attempt from the audio, says what to fix, and records the
//! recall pass. Questions still go to the model, which the note keeps up to date.
//!
//! Settings are in `[plugins.japanese]` (see [`Config`]). Without VOICEVOX installed the tutor
//! still works: readings come from the pack and no pitch is shown.
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod config;
mod content;
pub mod drill;
pub mod heard;
mod hints;
mod progress;
mod reading;
mod romaji;
pub mod score;
mod session;
mod tool;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use chrono::Local;
use emily_agent::Tool;
use emily_plugin::{CardSink, ListenPolicy, Plugin, PluginContext, TurnInput, TurnReply};
use emily_tts::voicevox::VoiceStyle;
use futures::future::BoxFuture;

pub use config::{Config, Strictness};
pub use reading::{Analyzer, VoicevoxAnalyzer};
pub use tool::{JapaneseTool, TEACHING_RULES};

use progress::Progress;
use score::{Checker, Scorer};
use session::Shared;

/// The Japanese tutor plugin.
pub struct JapanesePlugin {
    shared: Arc<Shared>,
}

impl JapanesePlugin {
    /// Build the tutor from its context: parse `[plugins.japanese]` and open the progress file
    /// in the plugin's data folder. Nothing heavy happens here: the content pack and VOICEVOX
    /// load the first time they are needed.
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
        let shared = Shared::new(
            config,
            content::pack(),
            Progress::load(&progress_path),
            analyzer,
            checker,
            ui,
            today,
        );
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

    /// English and Japanese, and a longer pause, while practice is on.
    fn listen_policy(&self) -> Option<ListenPolicy> {
        self.shared.listen_policy()
    }

    /// Where the practice stands, while it is on.
    fn note(&self) -> Option<String> {
        self.shared.note()
    }

    /// A conversation that ends takes practice with it.
    fn session_ended(&self) {
        self.shared.stop();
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

    #[test]
    fn without_the_scoring_model_no_turn_is_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = JapanesePlugin::new(context("", dir.path())).unwrap();
        plugin.shared().start(session::Focus::Kana);
        let turn = emily_plugin::TurnInput {
            text: "あ".into(),
            language: Some("ja".into()),
            confidence: Some(0.9),
            audio: Arc::from(vec![0.0; 8_000]),
        };
        assert!(!plugin.claims(&turn));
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
        let reading = reading::read("雨", Some(&analyzer), content::pack());
        assert_eq!(reading.kana, "あめ");
        assert_eq!(reading.romaji.as_deref(), Some("ame"));
        assert_eq!(reading.pitch().as_deref(), Some("high-low (A-me)"));
        assert_eq!(reading.credit.as_deref(), Some("VOICEVOX:No.7"));
    }
}
