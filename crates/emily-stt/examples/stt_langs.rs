//! Time `WhisperStt::transcribe` with a given language set.
//! Usage: cargo run --release -p emily-stt --example stt_langs -- <model.bin> <langs,comma> <wav>...
#![allow(clippy::unwrap_used, clippy::expect_used)]

use emily_stt::{SpeechToText, TranscribeOptions, WhisperStt};

fn read_wav(path: &str) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).unwrap();
    assert_eq!(r.spec().sample_rate, 16_000, "expects 16 kHz WAVs");
    r.samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32768.0)
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let stt = WhisperStt::load(std::path::Path::new(&args[1]), 0, true).unwrap();
    let opts = TranscribeOptions {
        languages: args[2]
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        // Optional: PREFER=ja tries Japanese first.
        prefer: std::env::var("PREFER").ok().filter(|s| !s.is_empty()),
        ..TranscribeOptions::default()
    };
    for wav in &args[3..] {
        let audio = read_wav(wav);
        let _ = stt.transcribe(&audio, &opts).unwrap(); // warm-up
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..5 {
            let t = stt.transcribe(&audio, &opts).unwrap();
            times.push(t.elapsed.as_millis());
            last = Some(t);
        }
        let t = last.unwrap();
        println!(
            "{wav}: {times:?} ms | lang={:?} conf={:.2} | {}",
            t.language, t.confidence, t.text
        );
    }
}
