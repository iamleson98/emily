//! Personal wake-word calibration on synthesized speech.
//!
//! `Kathy` is a US English voice whose "Hey Emily" the model hears as something like "CHA M IL Y"
//! or "SHE E M IL Y", so the built-in lines miss it, which is exactly the case calibration exists for.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use emily_wake::{Detector, TokenTable, WakeLabel, calibrate, keyword_lines, models, transcribe};

const PHRASE: &str = "hey emily";
const SENSITIVITY: f32 = 0.5;

/// Three takes of "Hey Emily" at different speaking rates, as a user's three recordings.
fn takes(voice: &str) -> Option<Vec<Vec<f32>>> {
    let mut out = Vec::new();
    for rate in [130, 175, 220] {
        out.push(common::synth_rate(voice, "Hey Emily", rate)?);
    }
    Some(out)
}

fn fires(det: &mut Detector, clip: &[f32]) -> bool {
    det.reset();
    det.scan(clip).iter().any(|d| d.label == WakeLabel::Wake)
}

#[test]
fn calibration_teaches_the_detector_a_voice_it_missed() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let Some(clips) = takes("Kathy") else { return };
    for c in &clips {
        println!("model hears: {}", transcribe(c, &dir).unwrap());
    }
    let lines = calibrate(&clips, &dir, PHRASE).expect("calibrate");
    println!("calibrated lines: {lines:?}");

    let mut before = Detector::new(&dir, PHRASE, SENSITIVITY).unwrap();
    let mut after = Detector::with_extra(&dir, PHRASE, SENSITIVITY, &lines).unwrap();
    let hit_before: Vec<bool> = clips.iter().map(|c| fires(&mut before, c)).collect();
    let hit_after: Vec<bool> = clips.iter().map(|c| fires(&mut after, c)).collect();
    println!("fires before {hit_before:?}, after {hit_after:?}");
    assert!(!lines.is_empty(), "this voice needs calibration");
    assert!(
        hit_before.iter().filter(|h| **h).count() < clips.len(),
        "the built-in lines should not already cover all takes (before: {hit_before:?})"
    );
    assert!(
        hit_after.iter().all(|h| *h),
        "after calibration: {hit_after:?}"
    );
}

#[test]
fn calibrated_lines_are_distinct_well_formed_and_not_built_in() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let files = models::locate(&dir).unwrap();
    let table = TokenTable::load(&files.tokens).unwrap();
    let builtin: Vec<String> = keyword_lines(PHRASE, &table, SENSITIVITY)
        .iter()
        .map(|l| l.split(" :").next().unwrap().to_owned())
        .collect();
    for voice in ["Kathy", "Rishi", "Samantha", "Karen"] {
        let Some(clips) = takes(voice) else { continue };
        let lines = calibrate(&clips, &dir, PHRASE).unwrap();
        println!("{voice}: {lines:?}");
        let mut uniq = lines.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), lines.len(), "{voice}: duplicates");
        for l in &lines {
            assert!(!builtin.contains(l), "{voice}: {l} is a built-in line");
            assert!(
                !l.contains([':', '#', '@']),
                "{voice}: {l} carries tuning fields"
            );
            let pieces: Vec<&str> = l.split_whitespace().collect();
            assert!(pieces[0].starts_with('▁'), "{l}");
            assert!(pieces.iter().all(|p| table.contains(p)), "{l}");
        }
    }
}

/// Calibrating with silence or noise must not invent a wake word.
#[test]
fn silence_and_noise_calibrate_to_nothing() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let mut state = 1u32;
    let noise: Vec<f32> = (0..32_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.2
        })
        .collect();
    let lines = calibrate(&[common::silence(2.0), noise, vec![]], &dir, PHRASE).unwrap();
    assert!(lines.is_empty(), "{lines:?}");
}

#[test]
fn calibration_reports_a_missing_model_and_a_bad_phrase() {
    let dir = tempfile::tempdir().unwrap();
    let err = calibrate(&[vec![0.0; 100]], dir.path(), PHRASE).unwrap_err();
    assert!(
        matches!(err, emily_wake::WakeError::ModelMissing { .. }),
        "{err}"
    );
    let Some(model) = common::model_dir() else {
        return;
    };
    let err = calibrate(&[vec![0.0; 100]], &model, " ,, ").unwrap_err();
    assert!(matches!(err, emily_wake::WakeError::BadPhrase(_)), "{err}");
}

/// The false-trigger corpus must stay silent with the calibrated lines added, for the voice
/// they were calibrated on and for others.
#[test]
fn calibrated_lines_do_not_cause_false_triggers() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let Some(clips) = takes("Kathy") else { return };
    let lines = calibrate(&clips, &dir, PHRASE).unwrap();
    let mut det = Detector::with_extra(&dir, PHRASE, SENSITIVITY, &lines).unwrap();
    let mut total = 0;
    for voice in ["Samantha", "Daniel", "Karen", "Kathy"] {
        for sentence in common::NEGATIVES {
            let Some(clip) = common::synth(voice, sentence) else {
                continue;
            };
            total += 1;
            det.reset();
            let hits = det.scan(&clip);
            // A stop is right when the sentence says "stop" (only acted on while Emily speaks).
            let says_stop = sentence.to_lowercase().contains("stop");
            let wrong: Vec<_> = hits
                .iter()
                .filter(|h| !(says_stop && h.label == emily_wake::WakeLabel::Stop))
                .collect();
            assert!(
                wrong.is_empty(),
                "false trigger with calibrated lines {lines:?}: {voice} saying {sentence:?}: {wrong:?}"
            );
        }
    }
    println!("no false trigger in {total} clips with lines {lines:?}");
    assert!(total > 0);
}
