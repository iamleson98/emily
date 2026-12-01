//! Learning how the user says the wake word.
//!
//! The keyword spotter is trained on a wide range of voices, but an accent or a habit can still
//! make "Hey Emily" miss. Calibration records the phrase a few times, lets the spotter's model
//! transcribe each recording as plain speech (`emily_wake::calibrate`) and keeps the distinct
//! spellings it came up with as extra keywords (`assistant.wake_extra_keywords`).
//!
//! The flow is shared by `emily wake calibrate` (prompts in the terminal) and the menu item
//! "Train Wake Word for My Voice…" (prompts in the overlay); they differ only in how they
//! announce a step and how they record a clip, which [`learn`] takes as closures. Everything
//! that can be decided without a microphone (the prompts, whether a clip is usable, tidying
//! the learned lines) is a pure function here.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use emily_audio::{AudioError, Capture, CaptureEvent, CaptureOptions, MicHub, Utterance};

use crate::mode_store;
use crate::tray::title_case;

/// Clips recorded.
pub const CLIPS: usize = 3;
/// How long each clip is recorded.
pub const CLIP_SECS: f32 = 2.5;
/// How many recordings are tried to get [`CLIPS`] usable ones.
pub const MAX_ATTEMPTS: usize = CLIPS + 3;
/// The most extra keyword lines kept: each one costs the spotter a little work on every audio
/// chunk, and a dozen spellings cover any one voice.
pub const MAX_KEYWORD_LINES: usize = 12;
/// A clip with less speech than this is "not heard".
const MIN_SPEECH_MS: u32 = 300;

/// What can go wrong while learning.
#[derive(Debug, thiserror::Error)]
pub enum TrainError {
    /// The microphone delivered only silence: access is denied.
    #[error(
        "the microphone delivered only silence; allow Emily in System Settings, Privacy and Security, Microphone"
    )]
    MicDenied,
    /// Too few clips had speech in them.
    #[error("I could not hear you say the phrase clearly enough; try again somewhere quieter")]
    NotHeard,
    /// The recogniser found nothing to learn.
    #[error("no pronunciation could be learned from those recordings; try again, a bit slower")]
    NothingLearned,
    /// The microphone could not be used.
    #[error("microphone: {0}")]
    Audio(#[from] AudioError),
    /// The spotter's model failed.
    #[error("{0}")]
    Model(String),
    /// The result could not be saved to the config file.
    #[error("could not save the config: {0:#}")]
    Save(anyhow::Error),
    /// It was cancelled.
    #[error("cancelled")]
    Cancelled,
}

/// "Say “Hey Emily” now… (1/3)".
pub fn prompt_text(phrase: &str, index: usize, total: usize) -> String {
    format!(
        "Say \u{201C}{}\u{201D} now\u{2026} ({index}/{total})",
        title_case(phrase)
    )
}

/// The prompt for a clip that has to be done again.
pub fn retry_text(phrase: &str, index: usize, total: usize, why: &Unusable) -> String {
    let reason = match why {
        Unusable::NoSpeech => "I didn't hear that.",
        Unusable::Silent => "Nothing came through the microphone.",
    };
    format!(
        "{reason} Say \u{201C}{}\u{201D} again\u{2026} ({index}/{total})",
        title_case(phrase)
    )
}

/// The line shown while the recordings are being analysed.
pub const LEARNING_TEXT: &str = "Learning your voice\u{2026}";

/// Why a recording cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    /// No speech was detected in it.
    NoSpeech,
    /// Digital silence: microphone access is denied.
    Silent,
}

/// Is `clip` something the spotter can learn from?
pub fn judge_clip(clip: &Utterance) -> Result<(), Unusable> {
    if clip.silent_input {
        Err(Unusable::Silent)
    } else if clip.speech_ms < MIN_SPEECH_MS || clip.samples.is_empty() {
        Err(Unusable::NoSpeech)
    } else {
        Ok(())
    }
}

/// Tidy what the spotter's model returned: trim, drop empty and repeated lines (keeping the
/// order, most likely first) and keep at most [`MAX_KEYWORD_LINES`].
pub fn tidy_lines(raw: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    raw.into_iter()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty() && seen.insert(l.clone()))
        .take(MAX_KEYWORD_LINES)
        .collect()
}

/// Mark `lines` as calibrated for `phrase` (` @hey_emily`), so that a later change of the wake
/// phrase (or of the assistant's name) does not leave them firing on the old one: the detector
/// ignores learned lines tagged for another phrase.
pub fn tag_lines(lines: Vec<String>, phrase: &str) -> Vec<String> {
    let label = emily_wake::label_for(phrase);
    lines.into_iter().map(|l| format!("{l} @{label}")).collect()
}

/// A short report of what was learned, for the terminal.
pub fn learned_summary(lines: &[String]) -> String {
    let mut out = format!(
        "Learned {} way{} of hearing you say the phrase:\n",
        lines.len(),
        if lines.len() == 1 { "" } else { "s" }
    );
    for line in lines {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A step the caller should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Ask the user to say the phrase (the text is ready to show).
    Say(String),
    /// A clip was not usable: ask again.
    SayAgain(String),
    /// Analysing the recordings.
    Learning,
}

/// Record clips until there are `total` usable ones (at most [`MAX_ATTEMPTS`] tries). Each
/// attempt is announced first; `record` produces one recording.
pub async fn collect_clips<F, Fut>(
    phrase: &str,
    total: usize,
    mut announce: impl FnMut(Step),
    mut record: F,
) -> Result<Vec<Vec<f32>>, TrainError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Utterance, AudioError>>,
{
    let mut clips = Vec::with_capacity(total);
    let mut retry: Option<Unusable> = None;
    let mut silent_attempts = 0;
    for _ in 0..MAX_ATTEMPTS {
        if clips.len() == total {
            break;
        }
        let index = clips.len() + 1;
        announce(match &retry {
            None => Step::Say(prompt_text(phrase, index, total)),
            Some(why) => Step::SayAgain(retry_text(phrase, index, total, why)),
        });
        let clip = record().await?;
        match judge_clip(&clip) {
            Ok(()) => {
                retry = None;
                clips.push(clip.samples);
            }
            Err(Unusable::Silent) => {
                // A denied microphone will not get better by asking again.
                silent_attempts += 1;
                if silent_attempts >= 2 {
                    return Err(TrainError::MicDenied);
                }
                retry = Some(Unusable::Silent);
            }
            Err(why) => retry = Some(why),
        }
    }
    if clips.len() < total {
        return Err(TrainError::NotHeard);
    }
    Ok(clips)
}

/// The whole flow: collect the clips, let the spotter's model decode them, tidy the lines and
/// save them to the config file at `config_path`. Returns the lines saved.
pub async fn learn<F, Fut>(
    phrase: &str,
    model_dir: &Path,
    config_path: &Path,
    announce: impl FnMut(Step),
    record: F,
) -> Result<Vec<String>, TrainError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Utterance, AudioError>>,
{
    let mut announce = announce;
    let clips = collect_clips(phrase, CLIPS, &mut announce, record).await?;
    announce(Step::Learning);
    let (dir, words) = (model_dir.to_owned(), phrase.to_owned());
    let raw = tokio::task::spawn_blocking(move || emily_wake::calibrate(&clips, &dir, &words))
        .await
        .map_err(|e| TrainError::Model(format!("the analysis task failed: {e}")))?
        .map_err(|e| TrainError::Model(e.to_string()))?;
    let lines = tag_lines(tidy_lines(raw), phrase);
    if lines.is_empty() {
        return Err(TrainError::NothingLearned);
    }
    let (path, to_save) = (config_path.to_owned(), lines.clone());
    tokio::task::spawn_blocking(move || mode_store::persist_wake_keywords(&path, &to_save))
        .await
        .map_err(|e| TrainError::Model(format!("the saving task failed: {e}")))?
        .map_err(TrainError::Save)?;
    Ok(lines)
}

/// What recording one clip takes.
#[derive(Clone)]
pub struct Recorder {
    /// The shared microphone; `None` opens the device directly (`emily wake calibrate`).
    pub hub: Option<MicHub>,
    /// The configured input device (used when there is no hub).
    pub device: Option<String>,
}

impl Recorder {
    /// Record [`CLIP_SECS`] seconds of audio.
    pub async fn clip(&self) -> Result<Utterance, AudioError> {
        let length = Duration::from_secs_f32(CLIP_SECS);
        let opts = CaptureOptions {
            device: self.device.clone(),
            max_duration: length,
            // Longer than the clip: only the time limit ends it, so the whole window is kept.
            end_silence: length + Duration::from_secs(1),
            min_speech: Duration::from_millis(100),
            pause_after: None,
            voice: None,
        };
        let hub = self.hub.clone();
        let (capture, mut events) = tokio::task::spawn_blocking(move || match hub {
            Some(hub) => Capture::start_from_hub(&hub, opts, None),
            None => Capture::start(opts),
        })
        .await
        .map_err(|e| AudioError::Thread(e.to_string()))??;
        // The capture reports when the time is up; the sleep is the backstop if it never does.
        let deadline = tokio::time::sleep(length + Duration::from_secs(2));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Some(CaptureEvent::MaxDurationReached) | None => break,
                    Some(_) => {}
                },
                () = &mut deadline => break,
            }
        }
        tokio::task::spawn_blocking(move || capture.finish())
            .await
            .map_err(|e| AudioError::Thread(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    fn clip(speech_ms: u32, silent: bool) -> Utterance {
        Utterance {
            samples: vec![0.1; 16_000],
            speech_ms,
            silent_input: silent,
            pause_id: None,
            extended: false,
            voice: None,
            ignored_ms: 0,
            trailing_silence_ms: 0,
        }
    }

    #[test]
    fn prompts_name_the_phrase_and_the_count() {
        assert_eq!(
            prompt_text("hey emily", 1, 3),
            "Say \u{201C}Hey Emily\u{201D} now\u{2026} (1/3)"
        );
        assert_eq!(
            prompt_text("ok computer", 3, 3),
            "Say \u{201C}Ok Computer\u{201D} now\u{2026} (3/3)"
        );
        assert!(retry_text("hey emily", 2, 3, &Unusable::NoSpeech).contains("didn't hear"));
        assert!(retry_text("hey emily", 2, 3, &Unusable::NoSpeech).ends_with("(2/3)"));
        assert!(retry_text("hey emily", 2, 3, &Unusable::Silent).contains("microphone"));
    }

    #[test]
    fn a_clip_needs_speech_and_a_working_microphone() {
        assert_eq!(judge_clip(&clip(1200, false)), Ok(()));
        assert_eq!(judge_clip(&clip(MIN_SPEECH_MS, false)), Ok(()));
        assert_eq!(
            judge_clip(&clip(MIN_SPEECH_MS - 1, false)),
            Err(Unusable::NoSpeech)
        );
        assert_eq!(judge_clip(&clip(0, false)), Err(Unusable::NoSpeech));
        assert_eq!(judge_clip(&clip(1200, true)), Err(Unusable::Silent));
        let empty = Utterance {
            samples: Vec::new(),
            speech_ms: 900,
            silent_input: false,
            pause_id: None,
            extended: false,
            voice: None,
            ignored_ms: 0,
            trailing_silence_ms: 0,
        };
        assert_eq!(judge_clip(&empty), Err(Unusable::NoSpeech));
    }

    #[test]
    fn learned_lines_are_trimmed_deduplicated_and_capped() {
        let raw = vec![
            " \u{2581}HE Y \u{2581}J A V I S ".to_owned(),
            String::new(),
            "   ".to_owned(),
            "\u{2581}HE Y \u{2581}J A V I S".to_owned(),
            "\u{2581}HI \u{2581}J A R V I S".to_owned(),
        ];
        assert_eq!(
            tidy_lines(raw),
            vec![
                "\u{2581}HE Y \u{2581}J A V I S".to_owned(),
                "\u{2581}HI \u{2581}J A R V I S".to_owned()
            ]
        );
        let many: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        let kept = tidy_lines(many);
        assert_eq!(kept.len(), MAX_KEYWORD_LINES);
        assert_eq!(kept[0], "line 0", "the most likely come first");
        assert!(tidy_lines(Vec::new()).is_empty());
    }

    #[test]
    fn learned_lines_are_tagged_with_the_phrase_they_belong_to() {
        assert_eq!(
            tag_lines(vec!["▁HE Y ▁EM I LY".to_owned()], "Hey, Emily!"),
            ["▁HE Y ▁EM I LY @hey_emily"]
        );
    }

    #[test]
    fn the_summary_lists_every_line() {
        let text = learned_summary(&["a b".to_owned(), "c d".to_owned()]);
        assert_eq!(
            text,
            "Learned 2 ways of hearing you say the phrase:\n  a b\n  c d\n"
        );
        assert!(learned_summary(&["x".to_owned()]).starts_with("Learned 1 way of"));
    }

    /// Runs `collect_clips` over scripted recordings; returns the outcome and the announcements.
    async fn run(
        script: Vec<Result<Utterance, AudioError>>,
    ) -> (Result<usize, TrainError>, Vec<Step>) {
        let script = RefCell::new(script.into_iter());
        let steps = RefCell::new(Vec::new());
        let outcome = collect_clips(
            "hey emily",
            3,
            |s| steps.borrow_mut().push(s),
            || {
                let next = script
                    .borrow_mut()
                    .next()
                    .expect("no more recordings scripted");
                async move { next }
            },
        )
        .await
        .map(|clips| clips.len());
        (outcome, steps.into_inner())
    }

    #[tokio::test]
    async fn three_good_clips_are_three_prompts() {
        let (outcome, steps) = run(vec![
            Ok(clip(900, false)),
            Ok(clip(900, false)),
            Ok(clip(900, false)),
        ])
        .await;
        assert_eq!(outcome.expect("clips"), 3);
        assert_eq!(
            steps,
            vec![
                Step::Say(prompt_text("hey emily", 1, 3)),
                Step::Say(prompt_text("hey emily", 2, 3)),
                Step::Say(prompt_text("hey emily", 3, 3)),
            ]
        );
    }

    #[tokio::test]
    async fn a_clip_without_speech_is_asked_for_again_without_losing_count() {
        let (outcome, steps) = run(vec![
            Ok(clip(900, false)),
            Ok(clip(0, false)),
            Ok(clip(900, false)),
            Ok(clip(900, false)),
        ])
        .await;
        assert_eq!(outcome.expect("clips"), 3);
        assert_eq!(steps.len(), 4);
        assert!(
            matches!(&steps[2], Step::SayAgain(t) if t.ends_with("(2/3)")),
            "{steps:?}"
        );
        // Once a retry succeeds the next prompt is an ordinary one again.
        assert_eq!(steps[3], Step::Say(prompt_text("hey emily", 3, 3)));
    }

    #[tokio::test]
    async fn too_many_misses_give_up() {
        let misses: Vec<_> = (0..MAX_ATTEMPTS).map(|_| Ok(clip(0, false))).collect();
        let (outcome, steps) = run(misses).await;
        assert!(matches!(outcome, Err(TrainError::NotHeard)));
        assert_eq!(steps.len(), MAX_ATTEMPTS);
    }

    #[tokio::test]
    async fn a_denied_microphone_stops_after_a_second_silent_clip() {
        let (outcome, steps) = run(vec![Ok(clip(0, true)), Ok(clip(0, true))]).await;
        assert!(matches!(outcome, Err(TrainError::MicDenied)));
        assert_eq!(steps.len(), 2);
    }

    #[tokio::test]
    async fn a_microphone_error_is_passed_on() {
        let (outcome, _) = run(vec![Err(AudioError::NoInputDevice)]).await;
        assert!(matches!(
            outcome,
            Err(TrainError::Audio(AudioError::NoInputDevice))
        ));
    }

    #[tokio::test]
    async fn the_recorder_is_asked_exactly_as_often_as_needed() {
        let calls = Cell::new(0);
        let outcome = collect_clips(
            "hey emily",
            2,
            |_| {},
            || {
                calls.set(calls.get() + 1);
                async { Ok(clip(900, false)) }
            },
        )
        .await
        .expect("clips");
        assert_eq!(outcome.len(), 2);
        assert_eq!(calls.get(), 2);
    }
}
