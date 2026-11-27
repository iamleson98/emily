//! Synthesize one sentence with a Kokoro bundle and report load time, RTF and the WAV written.
//! Peak RSS: `/usr/bin/time -l cargo-target/release/examples/tts_bench <dir> <out.wav> [threads] [text]`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::time::Instant;

use javis_tts::KokoroTts;
use javis_tts::TextToSpeech;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let threads: u32 = args.get(3).map_or(0, |t| t.parse().unwrap());
    let text = args.get(4).map_or(
        "The weather in Hanoi today is warm and humid, with a light breeze in the evening.",
        String::as_str,
    );
    let t = Instant::now();
    let tts = KokoroTts::load(Path::new(&args[1]), "af_heart", 1.0, threads).unwrap();
    println!("load: {:?}", t.elapsed());
    let runs: usize = std::env::var("RUNS").map_or(3, |r| r.parse().unwrap());
    for i in 0..runs {
        let t = Instant::now();
        let speech = tts.synthesize(text).unwrap();
        let took = t.elapsed().as_secs_f32();
        let dur = speech.samples.len() as f32 / speech.sample_rate as f32;
        println!(
            "run {i}: audio {dur:.2}s in {took:.2}s, RTF {:.3}",
            took / dur
        );
        if i == 0 {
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
    }
}
