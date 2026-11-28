//! Sanity measurement of the speaker model with synthetic voices (macOS only).
//!
//! `cargo run --release -p emily-voiceid --example voice_check`
//!
//! Generates speech with `say -o <file>` (this writes files only; it never plays sound), builds a
//! profile from five "Samantha" sentences and prints how other sentences, other voices,
//! 1.5 s windows and mixtures score, plus the time per embedding and the memory use. Synthetic
//! voices are only a sanity check, not a replacement for real speakers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use emily_voiceid::{VoiceModel, build_profile, cosine, models};

const ENROLL: [&str; 5] = [
    "The weather is nice today, so we might walk to the park.",
    "Please set a timer for ten minutes and remind me about the tea.",
    "My brother lives near the sea and he loves fishing on quiet mornings.",
    "Could you tell me what is on my calendar for tomorrow afternoon?",
    "A small yellow bird sat on the fence and sang for a long time.",
];
const OTHER: [&str; 5] = [
    "I would like to hear the news about the football game from last night.",
    "Turn down the lights in the kitchen and play some relaxing music.",
    "The train to the city leaves at half past seven every single morning.",
    "Write a short note to my teacher about the homework that is due on Friday.",
    "How many people live in this town, and when was the old bridge built?",
];
const VOICES: [&str; 7] = [
    "Daniel", "Karen", "Moira", "Fred", "Tessa", "Rishi", "Ralph",
];

fn say(voice: &str, text: &str, out: &Path) {
    let mut child = Command::new("say")
        .args(["-v", voice, "-o"])
        .arg(out)
        .arg("--data-format=LEF32@16000")
        .arg(text)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn say");
    let start = Instant::now();
    loop {
        if child.try_wait().expect("wait").is_some() {
            return;
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            panic!("say hung for voice {voice}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read(path: &Path) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).expect("open wav");
    let spec = r.spec();
    assert_eq!(spec.sample_rate, 16_000, "{spec:?}");
    match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().map(Result::unwrap).collect(),
        hound::SampleFormat::Int => r
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32768.0)
            .collect(),
    }
}

/// Drop leading and trailing near-silence.
fn trim(x: &[f32]) -> Vec<f32> {
    let loud = |s: &f32| s.abs() > 0.01;
    let a = x.iter().position(loud).unwrap_or(0);
    let b = x.iter().rposition(loud).map_or(x.len(), |i| i + 1);
    x[a..b].to_vec()
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

/// Overlap `a` and `b`, with `b` scaled to `db` dB relative to `a`'s level.
fn mix(a: &[f32], b: &[f32], db: f32) -> Vec<f32> {
    let gain = rms(a) / rms(b).max(1e-9) * 10f32.powf(db / 20.0);
    let n = a.len().max(b.len());
    (0..n)
        .map(|i| a.get(i).copied().unwrap_or(0.0) + gain * b.get(i).copied().unwrap_or(0.0))
        .collect()
}

fn rss_mb() -> f64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<f64>()
        .unwrap_or(0.0)
        / 1024.0
}

fn stats(name: &str, scores: &[f32]) {
    let min = scores.iter().copied().fold(f32::MAX, f32::min);
    let max = scores.iter().copied().fold(f32::MIN, f32::max);
    let mean = scores.iter().sum::<f32>() / scores.len() as f32;
    println!(
        "{name:<34} n={:<2} min {min:+.2}  mean {mean:+.2}  max {max:+.2}",
        scores.len()
    );
}

fn main() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("emily-voice-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let clip = |voice: &str, tag: &str, text: &str| -> Vec<f32> {
        let path = dir.join(format!("{voice}-{tag}.wav"));
        say(voice, text, &path);
        trim(&read(&path))
    };

    let rss_before = rss_mb();
    let model_path = models::model_path().expect("models dir");
    let model = VoiceModel::load(&model_path).expect("model installed");
    let rss_after = rss_mb();
    println!(
        "process RSS: {rss_before:.0} MB before loading the model, {rss_after:.0} MB after (+{:.0} MB)",
        rss_after - rss_before
    );

    let enroll: Vec<Vec<f32>> = ENROLL
        .iter()
        .enumerate()
        .map(|(i, t)| clip("Samantha", &format!("e{i}"), t))
        .collect();
    let embeds: Vec<Vec<f32>> = enroll.iter().map(|c| model.embed(c).unwrap()).collect();
    let (profile, own) = build_profile(&embeds).unwrap();
    println!("enroll clip scores vs the others: {own:.2?}");
    let score = |x: &[f32]| cosine(&model.embed(x).unwrap(), &profile.embedding);

    let same: Vec<Vec<f32>> = OTHER
        .iter()
        .enumerate()
        .map(|(i, t)| clip("Samantha", &format!("o{i}"), t))
        .collect();
    let same_scores: Vec<f32> = same.iter().map(|c| score(c)).collect();
    stats("Samantha, other sentences", &same_scores);

    let window = 24_000; // 1.5 s
    let win = |c: &[f32]| c[c.len() / 4..c.len() / 4 + window.min(c.len() / 2)].to_vec();
    let same_win: Vec<f32> = same.iter().map(|c| score(&win(c))).collect();
    stats("Samantha, 1.5 s windows", &same_win);

    let mut diff_all = Vec::new();
    let mut diff_win = Vec::new();
    let mut daniel = Vec::new();
    for v in VOICES {
        let clips: Vec<Vec<f32>> = OTHER
            .iter()
            .enumerate()
            .map(|(i, t)| clip(v, &format!("o{i}"), t))
            .collect();
        let s: Vec<f32> = clips.iter().map(|c| score(c)).collect();
        stats(&format!("{v}, full sentences"), &s);
        diff_all.extend(&s);
        diff_win.extend(clips.iter().map(|c| score(&win(c))));
        if v == "Daniel" {
            daniel = clips;
        }
    }
    stats("other voices, all sentences", &diff_all);
    stats("other voices, 1.5 s windows", &diff_win);

    println!("-- mixtures (Samantha speaks sentence k, Daniel a different sentence) --");
    for (db, name) in [
        (-6.0, "Samantha + Daniel at -6 dB"),
        (0.0, "Samantha + Daniel at 0 dB"),
        (6.0, "Samantha + Daniel at +6 dB"),
    ] {
        let s: Vec<f32> = (0..5)
            .map(|k| score(&mix(&same[k], &daniel[(k + 1) % 5], db)))
            .collect();
        stats(name, &s);
    }

    println!("-- speed (release build recommended) --");
    let long: Vec<f32> = same.iter().flatten().copied().collect();
    for (name, secs) in [("1.5 s", 1.5), ("5 s", 5.0)] {
        let n = (secs * 16_000.0) as usize;
        let x = &long[..n.min(long.len())];
        model.embed(x).unwrap(); // warm up
        let runs = 10;
        let t = Instant::now();
        for _ in 0..runs {
            model.embed(x).unwrap();
        }
        println!(
            "{name} of audio: {:.0} ms per embedding",
            t.elapsed().as_secs_f64() * 1000.0 / f64::from(runs)
        );
    }
    println!("process RSS at the end: {:.0} MB", rss_mb());
    println!(
        "thresholds: accept at {:.2}, reject below {:.2}",
        emily_audio::ACCEPT_AT,
        emily_audio::REJECT_BELOW
    );
    let _ = std::fs::remove_dir_all(&dir);
}
