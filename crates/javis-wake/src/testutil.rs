//! Helpers for unit tests that need the real model and macOS speech synthesis.

use std::path::PathBuf;

use crate::models;

/// The installed KWS model directory, or `None` (with a note on stderr) so the test can skip.
pub(crate) fn model_dir() -> Option<PathBuf> {
    let dir = match std::env::var_os("JAVIS_WAKE_MODEL_DIR") {
        Some(d) => PathBuf::from(d),
        None => models::resolve_dir(models::KWS_EN, &javis_core::paths::models_dir().ok()?),
    };
    if models::locate(&dir).is_ok() {
        Some(dir)
    } else {
        eprintln!("SKIP: wake-word model not installed at {}", dir.display());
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
            Some(s) if s.success() => return javis_audio::read_wav_16k_mono(&wav).ok(),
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

/// Synthesize `text` with `say` as 16 kHz mono samples; `None` if unavailable.
pub(crate) fn synth(voice: &str, text: &str) -> Option<Vec<f32>> {
    run_say(voice, None, text)
}
