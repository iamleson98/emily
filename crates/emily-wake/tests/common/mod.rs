//! Helpers shared by the integration tests.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use emily_wake::models;

/// The installed KWS model directory, or `None` (and a note on stderr) if it is absent so the
/// calling test can skip. Honours `EMILY_WAKE_MODEL_DIR`.
pub fn model_dir() -> Option<PathBuf> {
    let dir = match std::env::var_os("EMILY_WAKE_MODEL_DIR") {
        Some(d) => PathBuf::from(d),
        None => models::resolve_dir(models::KWS_EN, &emily_core::paths::models_dir().ok()?),
    };
    if models::locate(&dir).is_ok() {
        Some(dir)
    } else {
        eprintln!(
            "SKIP: wake-word model not installed at {} (run `cargo run --release -p emily-wake \
             --example download_model`)",
            dir.display()
        );
        None
    }
}

/// Run `say` writing 16 kHz mono WAV audio of `text`, giving up (and retrying once) if the macOS
/// speech service hangs, which it does when several `say` processes compete.
fn run_say(voice: &str, rate: Option<u32>, text: &str) -> Option<Vec<f32>> {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().ok()?;
    let wav = dir.path().join("say.wav");
    for _attempt in 0..3 {
        let mut cmd = std::process::Command::new("say");
        cmd.args(["-v", voice]);
        if let Some(r) = rate {
            cmd.args(["-r", &r.to_string()]);
        }
        let mut child = cmd
            .arg("-o")
            .arg(&wav)
            .args(["--data-format=LEI16@16000", text])
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(25);
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        match status {
            Some(s) if s.success() => return emily_audio::read_wav_16k_mono(&wav).ok(),
            Some(_) => {
                eprintln!("SKIP: `say -v {voice}` failed (voice not installed?)");
                return None;
            }
            None => eprintln!("`say -v {voice}` hung; retrying"),
        }
    }
    eprintln!("SKIP: `say -v {voice}` kept hanging");
    None
}

/// Synthesize `text` with the macOS `say` command as 16 kHz mono samples, or `None` when `say`
/// or the voice is unavailable (the caller should skip and say so).
pub fn synth(voice: &str, text: &str) -> Option<Vec<f32>> {
    run_say(voice, None, text)
}

/// Like [`synth`] at `rate` words per minute.
pub fn synth_rate(voice: &str, text: &str, rate: u32) -> Option<Vec<f32>> {
    run_say(voice, Some(rate), text)
}

/// `n` seconds of digital silence.
pub fn silence(secs: f32) -> Vec<f32> {
    vec![0.0; (secs * 16_000.0) as usize]
}

/// Sentences that must never fire the detector: other assistants, ordinary speech, and "stop"
/// without the name.
pub const NEGATIVES: &[&str] = &[
    "The weather is nice today, let's go out",
    "Hey there, how is it going this morning?",
    "Can you check the schedule for Davis on Tuesday?",
    "Hey Siri, set a timer for ten minutes",
    "Okay Google, play some jazz music",
    "Hi everyone, welcome to the meeting, let's get started",
    "Turn the lights off in the kitchen please",
    "Hey Alexa, what is the weather like in Boston",
    // Words and names that sound a little like "Emily" (the near-homophones "Emil" and "Amelia"
    // cannot be told apart by the model and are not listed).
    "My family is coming over for dinner tonight",
    "I am feeling emotionally drained after that call",
    "That song has such a lovely melody",
    "Hey family, dinner is ready",
    "Hey Amy, what time is it",
    "He is a family man and he loves it",
    "Emily is coming to the party tonight",
    // "stop" without the name: may fire the stop label (a bare "stop"), never a wake.
    "Please stop the music right now",
    "Stop, that is enough for today",
    "I cannot stop laughing at this",
    "Davis said we should stop by on Tuesday",
    "Don't stop believing, hold on to that feeling",
];
