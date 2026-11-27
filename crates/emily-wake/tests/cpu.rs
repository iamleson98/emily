//! Real-time factor of the detector on a minute of mixed silence and speech.
//!
//! Lives in its own test binary (a single test) so nothing else competes for the CPU while it
//! measures. The detector runs on one thread, so wall time is a faithful proxy for CPU time.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Instant;

use emily_wake::{Detector, SAMPLE_RATE};

/// Target from the design: well under 5 % of one core for always-on listening.
// Typical RTF is ~0.03 on an M2 Pro; the limit leaves headroom for a busy machine (parallel builds).
const MAX_RTF: f64 = 0.10;

#[test]
fn real_time_factor_on_sixty_seconds_of_silence_and_speech() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let sentences = [
        "Hey Emily, what time is it?",
        "The weather is nice today, let's go out",
        "Can you check the schedule for Tuesday?",
        "Turn the lights off in the kitchen please",
    ];
    let mut clip: Vec<f32> = Vec::new();
    let mut i = 0;
    while clip.len() < 60 * SAMPLE_RATE as usize {
        let voice = ["Samantha", "Daniel", "Karen"][i % 3];
        if let Some(speech) = common::synth(voice, sentences[i % sentences.len()]) {
            clip.extend(speech);
        }
        clip.extend(common::silence(3.0)); // mostly quiet, like a room
        i += 1;
        assert!(i < 200, "could not synthesize speech with `say`");
    }
    clip.truncate(60 * SAMPLE_RATE as usize);

    let mut det = Detector::new(&dir, "hey emily", 0.5).expect("detector");
    let start = Instant::now();
    let hits = det.scan(&clip);
    let elapsed = start.elapsed().as_secs_f64();
    let rtf = elapsed / (clip.len() as f64 / f64::from(SAMPLE_RATE));
    println!(
        "{:.0} s of audio in {elapsed:.3} s: RTF {rtf:.4} (~{:.1} % of one core), {} detection(s)",
        clip.len() as f64 / f64::from(SAMPLE_RATE),
        rtf * 100.0,
        hits.len()
    );
    assert!(rtf < MAX_RTF, "RTF {rtf:.4} exceeds {MAX_RTF}");
}
