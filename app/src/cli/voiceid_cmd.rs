//! `emily voice ...`: teach Emily your voice so she can ignore other voices ("only my voice").
//!
//! * `enroll` records six short sentences, builds a voice profile and saves it privately.
//! * `test` records one sentence and shows how well it matches the profile.
//! * `status` and `forget` show or delete the profile.
//!
//! Recording goes through the same microphone path as conversations (including the macOS
//! echo canceller when it is on), so the profile matches how Emily hears you later. The
//! enrollment flow ([`run_enrollment`]) is separate from the terminal and the microphone (the
//! [`Studio`] trait), so it is tested with a script.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use emily_audio::{
    ACCEPT_AT, Capture, CaptureEvent, CaptureOptions, MicHub, REJECT_BELOW, Verdict, VoiceGate,
};
use emily_core::Config;
use emily_voiceid::{
    OUTLIER_BELOW, ProfileScorer, VoiceModel, VoiceProfile, build_profile, models, outliers,
    profile_path,
};

use super::{Ctx, VoiceCmd};
use crate::eval::record::{Studio, Take};

/// What the user reads aloud. Short, simple, with varied sounds (about 4 seconds each).
pub const SENTENCES: [&str; 6] = [
    "The quick brown fox jumps over the lazy dog.",
    "Please set a timer for ten minutes and turn off the lights.",
    "What is the weather like in London on Friday?",
    "My sister bought fresh bread, green apples and some cheese.",
    "Could you tell me a short story about a small yellow boat?",
    "Remind me to call the doctor tomorrow morning at nine.",
];
/// A sentence for `emily voice test`.
const TEST_SENTENCE: &str = "Hello Emily, this is my voice, and I am just talking normally.";
/// Clips with less speech than this are asked again.
pub const MIN_SPEECH_MS: u32 = 1500;
/// How many times one outlier clip is re-recorded.
const MAX_RETRIES: u8 = 2;
/// Silence after the last word that ends a recording.
const END_SILENCE: Duration = Duration::from_millis(1200);
/// Longest recording.
const MAX_CLIP: Duration = Duration::from_secs(20);
/// How long to wait for the first word.
const NO_SPEECH_TIMEOUT: Duration = Duration::from_secs(12);
/// How often the recording loop looks at the capture events.
const POLL: Duration = Duration::from_millis(30);

/// What an enrollment produced.
#[derive(Debug)]
pub struct Enrolled {
    /// The finished profile.
    pub profile: VoiceProfile,
    /// Each clip's score against the other clips.
    pub scores: Vec<f32>,
    /// Clips that still look odd after the retries.
    pub odd: Vec<usize>,
}

/// Show the sentence and record one good clip; `None` when the user quits.
fn record_clip<S: Studio>(
    studio: &mut S,
    embed: &mut dyn FnMut(&[f32]) -> Result<Vec<f32>>,
    label: &str,
    sentence: &str,
) -> Result<Option<Vec<f32>>> {
    loop {
        studio.show(&format!(
            "\n{label}  Read this aloud:\n    \u{201C}{sentence}\u{201D}"
        ));
        let Some(line) = studio.ask("Press Enter, then speak (q = stop) > ")? else {
            return Ok(None);
        };
        if matches!(line.trim().to_lowercase().as_str(), "q" | "quit" | "exit") {
            return Ok(None);
        }
        let take = studio.capture()?;
        if take.speech_ms < MIN_SPEECH_MS {
            studio.show(if take.speech_ms == 0 {
                "I did not hear anything. Check the microphone and try again."
            } else {
                "That was too short. Please read the whole sentence."
            });
            continue;
        }
        match embed(&take.samples) {
            Ok(e) => return Ok(Some(e)),
            Err(err) => studio.show(&format!(
                "I could not use that recording ({err}). Try again."
            )),
        }
    }
}

/// Walk through [`SENTENCES`], build the profile and re-record clips that do not fit the rest.
/// `Ok(None)` when the user quits before the end.
pub fn run_enrollment<S: Studio>(
    studio: &mut S,
    embed: &mut dyn FnMut(&[f32]) -> Result<Vec<f32>>,
) -> Result<Option<Enrolled>> {
    let total = SENTENCES.len();
    let mut embeddings = Vec::with_capacity(total);
    for (i, sentence) in SENTENCES.iter().enumerate() {
        let label = format!("[{}/{total}]", i + 1);
        match record_clip(studio, embed, &label, sentence)? {
            Some(e) => embeddings.push(e),
            None => return Ok(None),
        }
    }
    let mut retries = [0u8; SENTENCES.len()];
    loop {
        let (profile, scores) = build_profile(&embeddings)?;
        let again: Vec<usize> = outliers(&scores)
            .into_iter()
            .filter(|&i| retries[i] < MAX_RETRIES)
            .collect();
        if again.is_empty() {
            let odd = outliers(&scores);
            return Ok(Some(Enrolled {
                profile,
                scores,
                odd,
            }));
        }
        studio.show(&format!(
            "\n{} recording(s) sounded different from the others (noise, or another voice?). Let us record them again.",
            again.len()
        ));
        for i in again {
            retries[i] += 1;
            let label = format!("[again {}/{total}]", i + 1);
            match record_clip(studio, embed, &label, SENTENCES[i])? {
                Some(e) => embeddings[i] = e,
                None => return Ok(None),
            }
        }
    }
}

/// The real terminal and microphone.
struct Booth {
    hub: MicHub,
}

impl Booth {
    /// A hub like the app's: the configured device, with the echo canceller when conversations
    /// use it.
    fn new(cfg: &Config) -> Self {
        let device = Some(cfg.audio.input_device.clone()).filter(|d| !d.trim().is_empty());
        let hub = MicHub::new(device);
        if cfg.audio.use_echo_cancel() {
            hub.set_echo_cancel(true);
        }
        Self { hub }
    }
}

impl Studio for Booth {
    fn show(&mut self, message: &str) {
        println!("{message}");
    }

    fn ask(&mut self, prompt: &str) -> Result<Option<String>> {
        print!("{prompt}");
        std::io::stdout()
            .flush()
            .context("could not write to the terminal")?;
        let mut line = String::new();
        let n = std::io::stdin()
            .read_line(&mut line)
            .context("could not read from the terminal")?;
        Ok((n > 0).then(|| line.trim().to_owned()))
    }

    fn capture(&mut self) -> Result<Take> {
        println!("\n\u{25CF} Recording: speak now. I stop when you stop talking.");
        record_take(&self.hub, &mut |_| {}, &|| false)
    }
}

/// Record one enrollment sentence from `hub`: until the speaker stops (or 20 s, or nothing is
/// said for 12 s). `on_level` gets the microphone level (0..1) while recording; `cancelled` is
/// polled and ends the recording early (the clip is then thrown away by the caller). Used by
/// the terminal and by the Setup window.
pub fn record_take(
    hub: &MicHub,
    on_level: &mut dyn FnMut(f32),
    cancelled: &dyn Fn() -> bool,
) -> Result<Take> {
    let opts = CaptureOptions {
        device: None,
        max_duration: MAX_CLIP,
        end_silence: END_SILENCE,
        min_speech: Duration::from_millis(300),
        pause_after: None,
        // Enrolling: every voice is welcome.
        voice: None,
    };
    // A second subscription just for the level meter (the hub shares one microphone).
    let meter = hub.subscribe().ok();
    let (capture, mut events) = Capture::start_from_hub(hub, opts, None)
        .context("could not start recording (is microphone access allowed?)")?;
    let started = Instant::now();
    let mut heard = false;
    loop {
        if let Some(meter) = &meter {
            for chunk in meter.try_iter() {
                on_level(crate::gui::level_of(&chunk.samples));
            }
        }
        match events.try_recv() {
            Ok(CaptureEvent::SpeechStarted) => heard = true,
            Ok(CaptureEvent::SpeechEnded | CaptureEvent::MaxDurationReached) => break,
            Ok(_) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                std::thread::sleep(POLL);
            }
        }
        if cancelled()
            || (!heard && started.elapsed() > NO_SPEECH_TIMEOUT)
            || started.elapsed() > MAX_CLIP + Duration::from_secs(5)
        {
            break;
        }
    }
    let utterance = capture.finish().context("recording failed")?;
    if utterance.silent_input {
        bail!(
            "the microphone delivered only silence: allow microphone access for Emily (or your terminal) in {}",
            crate::errors::MIC_SETTINGS
        );
    }
    Ok(Take {
        samples: utterance.samples,
        speech_ms: utterance.speech_ms,
    })
}

/// Read one line from the terminal (`None` at end of input).
fn read_line() -> Result<Option<String>> {
    let mut line = String::new();
    let n = std::io::stdin()
        .read_line(&mut line)
        .context("could not read from the terminal")?;
    Ok((n > 0).then(|| line.trim().to_owned()))
}

fn ask_line(prompt: &str) -> Result<Option<String>> {
    print!("{prompt}");
    std::io::stdout()
        .flush()
        .context("could not write to the terminal")?;
    read_line()
}

fn is_yes(answer: Option<&str>) -> bool {
    matches!(
        answer.map(|a| a.trim().to_lowercase()).as_deref(),
        Some("y" | "yes")
    )
}

/// Run `emily voice ...`.
pub async fn run(cmd: VoiceCmd, ctx: &Ctx) -> Result<()> {
    match cmd {
        VoiceCmd::Enroll => enroll(ctx).await,
        VoiceCmd::Test => test(ctx).await,
        VoiceCmd::Status => status(ctx),
        VoiceCmd::Forget => forget(),
    }
}

/// Make sure the voice model is installed; asks before downloading it.
async fn ensure_model() -> Result<std::path::PathBuf> {
    let models_dir = emily_core::paths::models_dir()?;
    let path = models::model_path_in(&models_dir);
    if models::is_installed() {
        return Ok(path);
    }
    println!(
        "Emily needs a small voice model ({:.1} MB) to tell voices apart. It is downloaded once and then runs on your Mac.",
        models::MODEL.size_bytes as f64 / 1_000_000.0
    );
    let answer = tokio::task::spawn_blocking(|| ask_line("Download it now? (y/N) > "))
        .await
        .context("reading the terminal failed")??;
    if !is_yes(answer.as_deref()) {
        bail!("the voice model is needed; nothing was downloaded");
    }
    let mut last_pct = 101;
    models::ensure_model(&models_dir, |done, total| {
        let pct = (done * 100).checked_div(total).unwrap_or(0);
        if pct != last_pct && pct % 10 == 0 {
            last_pct = pct;
            eprintln!("  {pct}%");
        }
    })
    .await
    .context("could not download the voice model")
}

async fn load_model(path: std::path::PathBuf) -> Result<VoiceModel> {
    tokio::task::spawn_blocking(move || VoiceModel::load(&path))
        .await
        .context("loading the voice model failed")?
        .map_err(|e| anyhow!(e))
}

/// A one-line summary of the clip scores, in plain words.
pub fn summary_text(enrolled: &Enrolled) -> String {
    let lowest = enrolled
        .scores
        .iter()
        .copied()
        .fold(f32::INFINITY, f32::min);
    let mut text = format!(
        "Saved your voice from {} recordings. The recordings match each other well (lowest match {:.2}).",
        enrolled.profile.clips, lowest
    );
    if !enrolled.odd.is_empty() {
        text.push_str(&format!(
            " {} recording(s) still sounded different (below {OUTLIER_BELOW:.2}). If Emily often ignores you, run `emily voice enroll` again in a quiet room.",
            enrolled.odd.len()
        ));
    }
    text.push_str(
        "\nEmily now ignores voices that are clearly not yours. Her next conversation uses it (no restart needed). Check it with `emily voice test`.",
    );
    text
}

async fn enroll(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let path = profile_path()?;
    if VoiceProfile::load(&path).ok().flatten().is_some() || path.exists() {
        let answer = tokio::task::spawn_blocking(|| {
            ask_line("You already taught Emily your voice. Replace it? (y/N) > ")
        })
        .await
        .context("reading the terminal failed")??;
        if !is_yes(answer.as_deref()) {
            println!("Nothing changed.");
            return Ok(());
        }
    }
    let model_path = ensure_model().await?;
    let model = load_model(model_path).await?;

    println!(
        "I will show you {} short sentences. Read each one aloud in your normal voice, from where you normally sit. Quiet room, no video or music playing.",
        SENTENCES.len()
    );
    let result = tokio::task::spawn_blocking(move || {
        let mut booth = Booth::new(&cfg);
        run_enrollment(&mut booth, &mut |samples| {
            model.embed(samples).map_err(|e| anyhow!(e))
        })
    })
    .await
    .context("recording task failed")??;
    let Some(enrolled) = result else {
        println!("Stopped. Nothing was saved.");
        return Ok(());
    };
    enrolled.profile.save(&path)?;
    println!("\n{}", summary_text(&enrolled));
    Ok(())
}

/// What to say about a score.
pub fn verdict_text(verdict: Verdict) -> String {
    let score = verdict
        .score()
        .map_or("no score".to_owned(), |s| format!("{s:.2}"));
    let word = match verdict {
        Verdict::Mine(_) => "Your voice. Emily would listen.",
        Verdict::NotMine(_) => "Not your voice. Emily would ignore it.",
        Verdict::Unsure(None) => "Could not tell. Emily would listen (it fails open).",
        Verdict::Unsure(Some(_)) => "Not sure. Emily would listen.",
    };
    format!(
        "Score {score} (listens at {ACCEPT_AT:.2} or more, ignores below {REJECT_BELOW:.2}): {word}"
    )
}

async fn test(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let path = profile_path()?;
    let Some(profile) = VoiceProfile::load(&path)? else {
        bail!("no voice is saved yet: run `emily voice enroll` first");
    };
    let model = load_model(models::model_path()?).await?;
    let scorer = ProfileScorer::new(std::sync::Arc::new(model), profile)?;
    let gate = VoiceGate::new(std::sync::Arc::new(scorer));
    println!("Read this aloud:\n    \u{201C}{TEST_SENTENCE}\u{201D}");
    let take = tokio::task::spawn_blocking(move || -> Result<Option<Take>> {
        let mut booth = Booth::new(&cfg);
        if booth.ask("Press Enter, then speak > ")?.is_none() {
            return Ok(None);
        }
        booth.capture().map(Some)
    })
    .await
    .context("recording task failed")??;
    let Some(take) = take else { return Ok(()) };
    if take.speech_ms == 0 {
        bail!("I did not hear anything. Check the microphone and try again");
    }
    let verdict = tokio::task::spawn_blocking(move || gate.judge(&take.samples, take.speech_ms))
        .await
        .context("scoring task failed")?;
    println!("{}", verdict_text(verdict));
    Ok(())
}

/// The `emily voice status` text.
pub fn status_text(
    profile: Option<&VoiceProfile>,
    model_installed: bool,
    only_my_voice: bool,
) -> String {
    let mut lines = Vec::new();
    match profile {
        Some(p) => lines.push(format!(
            "Your voice is saved ({} recordings, made {}).",
            p.clips, p.created
        )),
        None => lines.push("No voice is saved yet. Run `emily voice enroll`.".to_owned()),
    }
    lines.push(format!(
        "Voice model: {}.",
        if model_installed {
            "installed"
        } else {
            "not installed (`emily voice enroll` downloads it)"
        }
    ));
    lines.push(format!(
        "Setting audio.only_my_voice: {}.",
        if only_my_voice { "on" } else { "off" }
    ));
    lines.join("\n")
}

fn status(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let profile = match VoiceProfile::load(&profile_path()?) {
        Ok(p) => p,
        Err(e) => {
            println!("The saved voice cannot be read: {e}");
            None
        }
    };
    println!(
        "{}",
        status_text(
            profile.as_ref(),
            models::is_installed(),
            cfg.audio.only_my_voice
        )
    );
    Ok(())
}

fn forget() -> Result<()> {
    let path = profile_path()?;
    if !path.exists() {
        println!("No voice is saved. Nothing to delete.");
        return Ok(());
    }
    let answer = ask_line("This deletes your saved voice. Type yes to continue > ")?;
    if answer.as_deref().map(str::trim) != Some("yes") {
        println!("Nothing was deleted.");
        return Ok(());
    }
    forget_at(&path)?;
    println!(
        "Your saved voice was deleted. From her next conversation Emily listens to every voice again."
    );
    Ok(())
}

fn forget_at(path: &Path) -> Result<()> {
    VoiceProfile::delete(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// Scripted takes; the "voice" of a take is its first sample, which `embed` maps to a vector.
    struct Script {
        takes: VecDeque<Take>,
        shown: Vec<String>,
        asks: usize,
        quit_at: Option<usize>,
    }

    impl Script {
        fn new(takes: Vec<Take>) -> Self {
            Self {
                takes: takes.into(),
                shown: Vec::new(),
                asks: 0,
                quit_at: None,
            }
        }
    }

    impl Studio for Script {
        fn show(&mut self, message: &str) {
            self.shown.push(message.to_owned());
        }
        fn ask(&mut self, _: &str) -> Result<Option<String>> {
            self.asks += 1;
            if self.quit_at == Some(self.asks) {
                return Ok(Some("q".into()));
            }
            Ok(Some(String::new()))
        }
        fn capture(&mut self) -> Result<Take> {
            self.takes.pop_front().context("out of takes")
        }
    }

    fn take(voice: f32, speech_ms: u32) -> Take {
        Take {
            samples: vec![voice; 16_000],
            speech_ms,
        }
    }

    /// Voice `v` (the first sample) becomes the direction at angle `v` radians.
    fn embed(samples: &[f32]) -> Result<Vec<f32>> {
        let a = samples[0];
        Ok(vec![a.cos(), a.sin(), 0.0])
    }

    #[test]
    fn six_good_clips_make_a_profile() {
        let takes = (0..6).map(|i| take(0.01 * i as f32, 2000)).collect();
        let mut s = Script::new(takes);
        let done = run_enrollment(&mut s, &mut embed).unwrap().unwrap();
        assert_eq!(done.profile.clips, 6);
        assert!(done.odd.is_empty());
        assert_eq!(s.asks, 6);
    }

    #[test]
    fn short_clips_are_asked_again() {
        let mut takes = vec![take(0.0, 800), take(0.0, 0)];
        takes.extend((0..6).map(|i| take(0.01 * i as f32, 2000)));
        let mut s = Script::new(takes);
        let done = run_enrollment(&mut s, &mut embed).unwrap().unwrap();
        assert_eq!(done.profile.clips, 6);
        assert!(s.shown.iter().any(|l| l.contains("too short")));
        assert!(s.shown.iter().any(|l| l.contains("did not hear")));
    }

    #[test]
    fn an_odd_clip_is_re_recorded_and_then_accepted() {
        // Clip 3 is a different "voice" (1.5 rad apart); the retry is good.
        let mut takes: Vec<Take> = (0..6)
            .map(|i| take(if i == 3 { 1.5 } else { 0.01 * i as f32 }, 2000))
            .collect();
        takes.push(take(0.02, 2000));
        let mut s = Script::new(takes);
        let done = run_enrollment(&mut s, &mut embed).unwrap().unwrap();
        assert!(done.odd.is_empty(), "{:?}", done.scores);
        assert!(s.shown.iter().any(|l| l.contains("again 4/6")));
        assert_eq!(s.asks, 7);
    }

    #[test]
    fn an_outlier_is_retried_at_most_twice_then_kept_with_a_warning() {
        let mut takes: Vec<Take> = (0..6)
            .map(|i| take(if i == 3 { 1.5 } else { 0.01 * i as f32 }, 2000))
            .collect();
        takes.push(take(1.5, 2000));
        takes.push(take(1.5, 2000));
        let mut s = Script::new(takes);
        let done = run_enrollment(&mut s, &mut embed).unwrap().unwrap();
        assert_eq!(done.odd, vec![3]);
        assert_eq!(s.asks, 8);
        assert!(summary_text(&done).contains("still sounded different"));
    }

    #[test]
    fn quitting_saves_nothing() {
        let takes = (0..6).map(|i| take(0.01 * i as f32, 2000)).collect();
        let mut s = Script::new(takes);
        s.quit_at = Some(3);
        assert!(run_enrollment(&mut s, &mut embed).unwrap().is_none());
    }

    #[test]
    fn yes_answers_and_texts() {
        assert!(is_yes(Some(" Y ")));
        assert!(is_yes(Some("yes")));
        assert!(!is_yes(Some("")));
        assert!(!is_yes(None));
        let no_profile = status_text(None, false, true);
        assert!(no_profile.contains("No voice is saved") && no_profile.contains("not installed"));
        assert!(verdict_text(Verdict::Mine(0.7)).contains("Your voice"));
        assert!(verdict_text(Verdict::NotMine(0.1)).contains("ignore"));
        assert!(verdict_text(Verdict::Unsure(None)).contains("no score"));
    }

    #[test]
    fn forgetting_deletes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voice_profile.json");
        std::fs::write(&path, b"{}").unwrap();
        forget_at(&path).unwrap();
        assert!(!path.exists());
        forget_at(&path).unwrap();
    }

    #[test]
    fn sentences_are_short_and_simple() {
        assert_eq!(SENTENCES.len(), 6);
        for s in SENTENCES {
            assert!(s.split_whitespace().count() <= 12, "{s}");
        }
    }
}
