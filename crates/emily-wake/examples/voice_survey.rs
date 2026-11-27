//! Say a text with every English macOS `say` voice and report, per voice, whether the wake
//! detector fires and what the model hears. For tuning the keyword variants of a wake phrase and
//! for false-trigger checks.
//!
//! `cargo run --release -p emily-wake --example voice_survey -- [--phrase "hey emily"]
//!  [--sens 0.5] [--extra "▁HE ▁E M IL Y"]... [--all] [--model DIR] "Hey Emily, what time is it?" "Emily stop." ...`
//!
//! `--extra` adds learned-style keyword lines (as `assistant.wake_extra_keywords` would), to try
//! a spelling before it goes into the built-in table.
//!
//! `--voice NAME` runs one voice only. `--quiet` prints only the voices on which the detector fired. `--only` uses just the `--extra` lines instead of the built-in ones.
//!
//! By default the novelty voices (Zarvox, Bells, Organ, ...) are skipped; `--all` includes them.
//! Each text is a separate row set; the summary counts the voices on which it was detected.

#![allow(clippy::expect_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};

use emily_wake::{Detector, Tuning, label_for, models, transcribe};

/// Voices that sing or distort; no one's real voice.
const NOVELTY: &[&str] = &[
    "Bad News",
    "Bahh",
    "Bells",
    "Boing",
    "Bubbles",
    "Cellos",
    "Wobble",
    "Good News",
    "Organ",
    "Superstar",
    "Trinoids",
    "Whisper",
    "Zarvox",
    "Jester",
];

fn english_voices(all: bool) -> Vec<String> {
    let out = Command::new("say")
        .args(["-v", "?"])
        .output()
        .expect("run say");
    let mut voices: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        // "Name (Region)   en_US    # sample text"
        let Some(at) = line.find(" en_") else {
            continue;
        };
        let name = line[..at].trim().to_owned();
        let base = name.split(" (").next().unwrap_or(&name);
        if !all && NOVELTY.contains(&base) {
            continue;
        }
        if !voices.contains(&name) {
            voices.push(name);
        }
    }
    voices
}

/// `say` for `text` as 16 kHz mono samples. The macOS speech service sometimes hangs, so each
/// attempt is killed after 25 s and tried again (twice).
fn synth(voice: &str, text: &str) -> Option<Vec<f32>> {
    use std::time::{Duration, Instant};
    let dir = std::env::temp_dir().join(format!("voice-survey-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let wav = dir.join("say.wav");
    for _attempt in 0..2 {
        let mut child = Command::new("say")
            .args(["-v", voice, "-o"])
            .arg(&wav)
            .args(["--data-format=LEI16@16000", text])
            .stderr(Stdio::null())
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
            Some(s) if s.success() => {
                let samples = emily_audio::read_wav_16k_mono(&wav).ok();
                let _ = std::fs::remove_file(&wav);
                return samples;
            }
            Some(_) => return None,
            None => eprintln!("`say -v {voice}` hung; retrying"),
        }
    }
    None
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut phrase = "hey emily".to_owned();
    let mut sens = 0.5f32;
    let mut all = false;
    let mut model: Option<PathBuf> = None;
    let mut texts = Vec::new();
    let mut extra: Vec<String> = Vec::new();
    let mut only = false;
    let mut quiet = false;
    let mut only_voice: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--phrase" => phrase = args.next().ok_or("--phrase needs a value")?,
            "--sens" => sens = args.next().ok_or("--sens needs a value")?.parse()?,
            "--model" => model = Some(args.next().ok_or("--model needs a value")?.into()),
            "--all" => all = true,
            "--only" => only = true,
            "--quiet" => quiet = true,
            "--voice" => only_voice = Some(args.next().ok_or("--voice needs a value")?),
            "--extra" => extra.push(args.next().ok_or("--extra needs a value")?),
            _ => texts.push(a),
        }
    }
    let dir = match model {
        Some(d) => d,
        None => models::resolve_dir(models::KWS_EN, &emily_core::paths::models_dir()?),
    };
    let mut det = if only {
        // Exactly the --extra lines (no built-in or stop lines), for ablations.
        let t = Tuning::from_sensitivity(sens);
        let lines: Vec<String> = extra
            .iter()
            .map(|p| {
                format!(
                    "{p} :{:.2} #{:.2} @{}",
                    t.boost,
                    t.threshold,
                    label_for(&phrase)
                )
            })
            .collect();
        Detector::from_lines(&dir, &phrase, &lines, t)?
    } else {
        Detector::with_extra(&dir, &phrase, sens, &extra)?
    };
    let mut voices = english_voices(all);
    if let Some(v) = &only_voice {
        voices.retain(|name| name == v);
    }
    println!(
        "phrase {phrase:?}, sensitivity {sens}, {} voices",
        voices.len()
    );
    for text in &texts {
        println!("\n== {text:?}");
        let (mut detected, mut tried) = (0, 0);
        for voice in &voices {
            let Some(clip) = synth(voice, text) else {
                continue;
            };
            tried += 1;
            det.reset();
            let hits = det.scan(&clip);
            if !hits.is_empty() {
                detected += 1;
            }
            if quiet && hits.is_empty() {
                continue;
            }
            let labels: Vec<String> = hits.iter().map(|h| format!("{:?}", h.label)).collect();
            let heard = transcribe(&clip, &dir).unwrap_or_default();
            println!(
                "{voice:<24} {:<9} {labels:?}  hears: {heard}",
                if hits.is_empty() { "-" } else { "DETECTED" }
            );
        }
        println!("-- {detected} of {tried} voices detected {text:?}");
    }
    Ok(())
}
