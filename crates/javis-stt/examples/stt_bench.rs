//! Benchmark whisper decoding options on WAV files.
//! Usage: cargo run --release -p javis-stt --example stt_bench -- <model.bin> <wav>...
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Instant;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

fn read_wav(path: &str) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).unwrap();
    let spec = r.spec();
    assert_eq!(spec.sample_rate, 16_000, "bench expects 16 kHz WAVs");
    r.samples::<i16>()
        .map(|s| s.unwrap() as f32 / 32768.0)
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ctx =
        WhisperContext::new_with_params(&args[1], WhisperContextParameters::default()).unwrap();
    let mut state = ctx.create_state().unwrap();
    for wav in &args[2..] {
        let audio = read_wav(wav);
        let secs = audio.len() as f32 / 16_000.0;
        println!("== {wav} ({secs:.1}s)");
        for (beam, no_ctx, short_ctx) in [
            (1, false, false),
            (1, true, false),
            (1, true, true),
            (5, true, false),
            (5, true, true),
        ] {
            let strat = if beam > 1 {
                SamplingStrategy::BeamSearch {
                    beam_size: beam,
                    patience: -1.0,
                }
            } else {
                SamplingStrategy::Greedy { best_of: 1 }
            };
            let mut p = FullParams::new(strat);
            p.set_language(Some("en"));
            p.set_no_timestamps(true);
            p.set_single_segment(true);
            p.set_no_context(no_ctx);
            p.set_suppress_blank(true);
            p.set_print_progress(false);
            p.set_print_realtime(false);
            p.set_print_special(false);
            if short_ctx {
                // 1500 encoder positions = 30 s, i.e. 50 per second; add 1 s margin, round up to 64.
                let ctx_len = (((secs + 1.0) * 50.0) as i32 + 63) / 64 * 64;
                p.set_audio_ctx(ctx_len.min(1500));
            }
            let t = Instant::now();
            state.full(p, &audio).unwrap();
            let ms = t.elapsed().as_millis();
            let text: String = state
                .as_iter()
                .map(|s| s.to_str_lossy().unwrap().to_string())
                .collect();
            println!(
                "  beam={beam} no_ctx={no_ctx} short_ctx={short_ctx}: {ms:>5} ms | {}",
                text.trim()
            );
        }
    }
}
