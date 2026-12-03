//! The plugin interface of Emily.
//!
//! A plugin is an optional ability (a language tutor, say) that is compiled in behind a cargo
//! feature and switched on in `[plugins.<id>]` of the config. It plugs into the app through a few
//! small hooks, all on [`Plugin`]:
//!
//! - [`Plugin::tools`]: tools the model may call;
//! - [`Plugin::claims`] / [`Plugin::answer`]: answer an understood user turn without the model;
//! - [`Plugin::turn_taken_back`]: undo a claimed turn the user carried on after;
//! - [`Plugin::note`]: a short note in the model's next user message;
//! - [`Plugin::check_in`]: something worth saying unprompted (the app decides whether to);
//! - [`Plugin::listen_policy`]: how Emily listens while the plugin is active;
//! - [`CardSink`] (in [`PluginContext`]): a card shown in the overlay.
//!
//! A plugin that is not compiled in or not enabled is never built, so it costs nothing. The core
//! never names a plugin: the app lists them in one place and hands the enabled ones over as a
//! [`PluginSet`].
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod card;
mod manifest;
mod set;

use std::path::PathBuf;
use std::sync::Arc;

use emily_agent::Tool;
use futures::future::BoxFuture;

pub use card::{Card, CardSink, Glyph, Segment, Tone};
pub use manifest::{Manifest, Setting, SettingKind, Status, Unit, Value};
pub use set::PluginSet;

/// One optional ability. Every hook has a do-nothing default, so a plugin implements only what
/// it uses.
pub trait Plugin: Send + Sync {
    /// Short stable name, `[a-z0-9_]`: the `[plugins.<id>]` config table and the note tag.
    fn id(&self) -> &'static str;

    /// Tools offered to the model. Must be the same for the whole session: tools are part of
    /// the cached prompt prefix.
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    /// Cheap and synchronous: does this plugin want to answer this understood user turn itself,
    /// with no model call?
    fn claims(&self, _turn: &TurnInput) -> bool {
        false
    }

    /// Answer a claimed turn. May do CPU work (use `spawn_blocking` inside). Called only after
    /// [`Plugin::claims`] returned `true`.
    fn answer(&self, _turn: TurnInput) -> BoxFuture<'_, TurnReply> {
        Box::pin(async { TurnReply::default() })
    }

    /// A claimed turn was taken back after [`Plugin::answer`] had run, before its reply was
    /// heard (the user carried on talking after a fast end of turn). Undo what `answer` changed:
    /// the same words come back joined with the rest, as a new turn. Called at most once per
    /// answered turn, after `answer` has finished.
    fn turn_taken_back(&self) {}

    /// Called on a blocking thread before the model answers a voice turn that no plugin
    /// claimed. A plugin may look at the audio and keep something for its next `note`. It may
    /// take a few hundred milliseconds, so do work only when it matters.
    fn hear(&self, _turn: &TurnInput) {}

    /// A short text for the model's next user message, for example what happened in claimed
    /// turns. `None` = nothing to say.
    fn note(&self) -> Option<String> {
        None
    }

    /// How Emily should listen while this plugin is active. `None` = the defaults.
    fn listen_policy(&self) -> Option<ListenPolicy> {
        None
    }

    /// Sentences this plugin's claimed turns say again and again ("Say it.", "Not quite."),
    /// each one a whole sentence exactly as it will be spoken (replies are spoken a sentence at
    /// a time). Emily synthesises them in advance, once, and remembers the audio, so they
    /// start without waiting for the voice. Empty = none.
    fn fixed_speech(&self) -> Vec<String> {
        Vec::new()
    }

    /// Is the answer Emily is about to listen for one short word or a single sound (a
    /// one-kana drill step)? Then the pause that ends the turn is shortened to the app's
    /// short-answer pause, whatever [`ListenPolicy::min_end_silence_ms`] asks, so the learner
    /// is not kept waiting after a one-syllable reply. Called each time listening starts;
    /// cheap and synchronous. `false` = the usual pause.
    fn expects_short_answer(&self) -> bool {
        false
    }

    /// Something the plugin would like Emily to say on her own, such as "reviews are waiting".
    /// Cheap and synchronous; called now and then while Emily is idle. It only says there is
    /// something: whether, when and how often it is spoken is the app's rule (quiet hours,
    /// daily limits, the user's mute). `None` = nothing to say.
    fn check_in(&self) -> Option<CheckIn> {
        None
    }

    /// The conversation ended: reset per-conversation state.
    fn session_ended(&self) {}
}

/// Something a plugin would like Emily to say unprompted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckIn {
    /// Which check-in this is (`tutor_due`): the kind the user can mute and the config can allow.
    pub kind: &'static str,
    /// What to say, in plain English.
    pub text: String,
}

/// An understood user turn, as offered to [`Plugin::claims`].
#[derive(Debug, Clone)]
pub struct TurnInput {
    /// What the recogniser heard.
    pub text: String,
    /// The language it detected, as a two-letter code.
    pub language: Option<String>,
    /// Recogniser confidence, 0 to 1.
    pub confidence: Option<f32>,
    /// This turn's speech: 16 kHz mono samples.
    pub audio: Arc<[f32]>,
}

/// A plugin's answer to a claimed turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnReply {
    /// Spoken, and shown like an assistant reply. May mix languages: the voice router picks the
    /// voice for each part.
    pub speech: String,
    /// Shown in the overlay when the speech starts.
    pub card: Option<Card>,
    /// What the plugin heard, shown as the user's words instead of the transcript (a drill shows
    /// the kana it heard, not the recogniser's English guess).
    pub heard: Option<String>,
}

/// How Emily listens while a plugin is active. Each field is `None` when the plugin has no wish.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListenPolicy {
    /// Replaces `stt.languages` for recognition (same meaning: the first is the primary).
    pub languages: Option<Vec<String>>,
    /// The pause that ends a turn is at least this long (a learner needs time to think). Raises
    /// both the normal end silence and the minimum of the fast end of turn.
    pub min_end_silence_ms: Option<u32>,
    /// The plugin judges this turn from the audio itself (a pronunciation drill): the
    /// transcript is only used to spot commands, so it is made fast (primary language only, no
    /// beam re-decode) and is never dropped for low confidence.
    pub audio_graded: Option<bool>,
    /// The follow-up window after a reply is at least this many seconds (a learner looks at the
    /// kana and thinks).
    pub min_follow_up_secs: Option<u32>,
    /// While set, a turn the recogniser is unsure of (empty or low confidence) is passed on as a
    /// turn instead of "I didn't catch that", and a bare "thank you" does not end the
    /// conversation: a learner's short Japanese is often heard as doubtful English.
    pub keep_doubtful: Option<bool>,
    /// Spoken once when the follow-up window ends with nobody speaking, after which the window
    /// opens one more time (a learner who is thinking is not left in silence, and one who has
    /// gone is let go).
    pub nudge: Option<String>,
    /// Words the recogniser should lean toward (a subject's own terms). Added together across
    /// plugins, not first-wins.
    pub vocabulary: Vec<String>,
}

/// What a plugin is given when it is built.
pub struct PluginContext {
    /// Its `[plugins.<id>]` table without `enabled`.
    pub config: toml::Value,
    /// Its own folder, `<data dir>/plugins/<id>`; created.
    pub data_dir: PathBuf,
    /// The folder of downloaded models.
    pub models_dir: PathBuf,
    /// Shows or clears the overlay card.
    pub ui: CardSink,
}
