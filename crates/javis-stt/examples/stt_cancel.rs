//! Measure how quickly a cancelled transcription returns.
//! Usage: cargo run --release -p javis-stt --example stt_cancel -- <model.bin> <wav> [cancel_after_ms...]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use javis_stt::{SpeechToText, TranscribeOptions, WhisperStt};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let stt = WhisperStt::load(
        std::path::Path::new(&args[1]),
        0,
        std::env::var_os("STT_CPU").is_none(),
    )
    .unwrap();
    let audio: Vec<f32> = if args[2] == "noise" {
        (0..160_000u32)
            .map(|i| ((i.wrapping_mul(2_654_435_761) >> 16) as f32 / 65_536.0 - 0.5) * 0.2)
            .collect()
    } else {
        let mut r = hound::WavReader::open(&args[2]).unwrap();
        r.samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32768.0)
            .collect()
    };
    let base = TranscribeOptions {
        languages: vec!["en".into()],
        ..TranscribeOptions::default()
    };
    let _ = stt.transcribe(&audio, &base);
    let t = Instant::now();
    let _ = stt.transcribe(&audio, &base);
    println!("uncancelled: {:?}", t.elapsed());
    for ms in args[3..].iter().map(|a| a.parse::<u64>().unwrap()) {
        let flag = Arc::new(AtomicBool::new(false));
        let opts = TranscribeOptions {
            cancel: Some(flag.clone()),
            ..base.clone()
        };
        let f = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(ms));
            f.store(true, Ordering::Relaxed);
        });
        let t = Instant::now();
        let res = stt.transcribe(&audio, &opts);
        println!(
            "cancel@{ms}ms -> {:?} after {:?}",
            res.map(|t| t.text),
            t.elapsed()
        );
    }
}
