//! Measure how much leading and trailing silence the Kokoro model puts around each chunk.
//!
//! `cargo run --release -p javis-tts --example silence_probe -- <model dir> [voice]`
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use javis_tts::polish::{finish_chunk, trim_silence};
use javis_tts::{KokoroTts, TextToSpeech};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let voice = args.get(2).map_or("af_heart", String::as_str);
    let tts = KokoroTts::load(Path::new(&args[1]), voice, 1.0, 0).unwrap();
    let texts = [
        "Sure.",
        "The weather in Hanoi today is warm and humid.",
        "It will be sunny this afternoon, with a light breeze,",
        "and then the evening cools down a little bit before",
        "Do you want me to set a reminder for tomorrow morning?",
        "Here are the three things you need to know:",
    ];
    println!("{:<60} {:>8} {:>8} {:>8}", "text", "audio", "lead", "trail");
    for text in texts {
        let speech = tts.synthesize(text).unwrap();
        let rate = f64::from(speech.sample_rate);
        // Leading/trailing time below 1% of the peak (the polish threshold, without the margin).
        let peak = speech.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let thr = peak * javis_tts::polish::SILENCE_RELATIVE_THRESHOLD;
        let first = speech.samples.iter().position(|s| s.abs() > thr).unwrap();
        let last = speech.samples.iter().rposition(|s| s.abs() > thr).unwrap();
        let ms = |n: usize| n as f64 * 1000.0 / rate;
        println!(
            "{:<60} {:>6.0}ms {:>6.0}ms {:>6.0}ms",
            text,
            ms(speech.samples.len()),
            ms(first),
            ms(speech.samples.len() - 1 - last),
        );
        let (trimmed, _) = trim_silence(&speech);
        let polished = finish_chunk(speech, text);
        println!(
            "{:<60} trimmed {:.0}ms, polished {:.0}ms",
            "",
            ms(trimmed.samples.len()),
            ms(polished.samples.len())
        );
    }
}
