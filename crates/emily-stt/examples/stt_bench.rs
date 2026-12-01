//! Compare old (no flash attention) and new (default) decoding on WAV files, using
//! the real `WhisperStt::transcribe` path.
//! Usage: stt_bench <model.bin> <wav>...   (env: GPU=0 for CPU, BEAM=5, LANGS=en,ja,
//! NEW_MODEL=<other.bin> to compare two model files instead)
#![allow(clippy::unwrap_used, clippy::expect_used)]

use emily_stt::{SpeechToText, TranscribeOptions, WhisperStt};
use std::path::Path;
use std::time::Instant;

fn read_wav(path: &str) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).unwrap();
    assert_eq!(r.spec().sample_rate, 16_000, "bench expects 16 kHz WAVs");
    r.samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32768.0)
        .collect()
}

fn norm(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let gpu = std::env::var("GPU").map_or(true, |v| v != "0");
    let beam = std::env::var("BEAM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let langs: Vec<String> = std::env::var("LANGS")
        .unwrap_or_else(|_| "en".into())
        .split(',')
        .map(str::to_owned)
        .collect();
    let model = Path::new(&args[1]);
    // Old: no flash attention. New: what `WhisperStt::load` does (flash attention with the GPU).
    // NEW_MODEL=<path>: compare two model files, both as production loads them.
    let flash = std::env::var("FLASH").map_or(gpu, |v| v != "0");
    let (old, new) = if let Ok(other) = std::env::var("NEW_MODEL") {
        (
            WhisperStt::load(model, 0, gpu).unwrap(),
            WhisperStt::load(Path::new(&other), 0, gpu).unwrap(),
        )
    } else {
        (
            WhisperStt::load_tuned(model, 0, gpu, false).unwrap(),
            WhisperStt::load_tuned(model, 0, gpu, flash).unwrap(),
        )
    };
    let opts = TranscribeOptions {
        languages: langs,
        vocabulary: vec!["Emily".into(), "Rust".into()],
        previous_text: Some("Open the notes.".into()),
        beam_size: beam,
        ..TranscribeOptions::default()
    };
    let audios: Vec<(String, Vec<f32>)> =
        args[2..].iter().map(|w| (w.clone(), read_wav(w))).collect();
    // Warm-up pass.
    for (_, a) in &audios {
        old.transcribe(a, &opts).unwrap();
        new.transcribe(a, &opts).unwrap();
    }
    let reps = 2;
    let mut buckets: [(Vec<f64>, Vec<f64>); 3] = Default::default();
    let mut diffs = 0;
    for (name, a) in &audios {
        let secs = a.len() as f32 / 16_000.0;
        let (mut to, mut tn) = (f64::MAX, f64::MAX);
        let (mut ro, mut rn) = (None, None);
        for _ in 0..reps {
            let t = Instant::now();
            ro = Some(old.transcribe(a, &opts).unwrap());
            to = to.min(t.elapsed().as_secs_f64() * 1000.0);
            let t = Instant::now();
            rn = Some(new.transcribe(a, &opts).unwrap());
            tn = tn.min(t.elapsed().as_secs_f64() * 1000.0);
        }
        let (ro, rn) = (ro.unwrap(), rn.unwrap());
        let same = norm(&ro.text) == norm(&rn.text);
        let exact = ro.text == rn.text;
        if !same {
            diffs += 1;
        }
        println!(
            "{} {:>5.1}s old {:>5.0}ms new {:>5.0}ms {} conf {:.2}/{:.2}\n   old: {:?}{}",
            if same {
                if exact { "OK  " } else { "OKp " }
            } else {
                "DIFF"
            },
            secs,
            to,
            tn,
            name.rsplit('/').next().unwrap(),
            ro.confidence,
            rn.confidence,
            ro.text,
            if same {
                String::new()
            } else {
                format!("\n   new: {:?}", rn.text)
            }
        );
        let b = if secs < 2.0 {
            0
        } else if secs < 5.0 {
            1
        } else {
            2
        };
        buckets[b].0.push(to);
        buckets[b].1.push(tn);
    }
    for (label, (o, n)) in ["<2s", "2-5s", "5-15s"].iter().zip(buckets.iter_mut()) {
        if o.is_empty() {
            continue;
        }
        let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
        println!(
            "{label:>6} n={:>2} old median {:>5.0} mean {:>5.0} | new median {:>5.0} mean {:>5.0}",
            o.len(),
            median(o),
            mean(o),
            median(n),
            mean(n)
        );
    }
    println!("text differences (ignoring case/punct): {diffs}");
}
