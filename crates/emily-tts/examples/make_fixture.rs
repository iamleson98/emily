//! Write a short synthetic speech WAV (24 kHz mono) used to make test fixtures.
//!
//! `cargo run --release -p emily-tts --example make_fixture -- <model dir> <out.wav> [text]`
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use emily_tts::polish::trim_silence;
use emily_tts::{KokoroTts, TextToSpeech};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let text = args.get(3).map_or(
        "Please remind me tomorrow morning to call the dentist and buy some milk.",
        String::as_str,
    );
    let tts = KokoroTts::load(Path::new(&args[1]), "af_heart", 1.0, 0).unwrap();
    let (speech, _) = trim_silence(&tts.synthesize(text).unwrap());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: speech.sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(&args[2], spec).unwrap();
    for s in &speech.samples {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)
            .unwrap();
    }
    w.finalize().unwrap();
}
