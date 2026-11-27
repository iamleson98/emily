//! End-to-end detection on synthesized speech (macOS `say`), through the same `Detector` core
//! the live microphone path uses. Skipped when the model or `say` is unavailable.
//!
//! Voices are split in two groups. `REQUIRED_VOICES` must trigger (a regression there is a bug);
//! `REPORTED_VOICES` are printed for information because a 3.3 M-parameter keyword spotter
//! cannot be expected to understand every synthetic or heavily accented voice.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use emily_wake::{Detector, REFRACTORY, WakeLabel};

const SENSITIVITY: f32 = 0.5;
const PHRASE: &str = "hey emily";

/// Must detect "Hey Emily, what time is it?" at the default sensitivity.
///
/// Samantha (US), Daniel (UK), Karen (AU), Moira (IE) and Tessa (ZA) cover the main English
/// accents.
const REQUIRED_VOICES: &[&str] = &["Samantha", "Daniel", "Karen", "Moira", "Tessa"];
/// Reported, not asserted: "Rishi" (IN) and "Fred" (a robotic voice, heard as "PA M IL Y") are
/// borderline, and what the model hears varies between synthesis runs.
const REPORTED_VOICES: &[&str] = &["Rishi", "Fred"];

const POSITIVE: &str = "Hey Emily, what time is it?";

fn detector(dir: &std::path::Path, sensitivity: f32) -> Detector {
    Detector::new(dir, PHRASE, sensitivity).expect("detector")
}

#[test]
fn detects_hey_emily_per_voice() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);
    let mut failures = Vec::new();
    println!("\n{:<10} {:<10} detections", "voice", "result");
    for voice in REQUIRED_VOICES.iter().chain(REPORTED_VOICES) {
        let Some(clip) = common::synth(voice, POSITIVE) else {
            println!("{voice:<10} skipped (no `say` voice)");
            continue;
        };
        det.reset();
        let hits = det.scan(&clip);
        let required = REQUIRED_VOICES.contains(voice);
        let verdict = if hits.is_empty() { "MISS" } else { "detected" };
        let times: Vec<String> = hits.iter().map(|h| format!("{:.1}s", h.at_secs)).collect();
        println!(
            "{voice:<10} {verdict:<10} {times:?}{}",
            if required { "" } else { "  (not asserted)" }
        );
        if required && hits.is_empty() {
            failures.push(*voice);
        }
        assert!(
            hits.len() <= 1,
            "{voice}: one utterance, {} detections",
            hits.len()
        );
    }
    assert!(
        failures.is_empty(),
        "required voices missed the wake phrase: {failures:?}"
    );
}

#[test]
fn does_not_trigger_on_other_speech() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);
    let mut total = 0;
    for voice in ["Samantha", "Daniel", "Karen", "Kathy"] {
        for sentence in common::NEGATIVES {
            let Some(clip) = common::synth(voice, sentence) else {
                continue;
            };
            det.reset();
            total += 1;
            let hits = det.scan(&clip);
            // A bare "stop" may fire on a sentence that says it (it only stops Emily while she
            // speaks); a wake, or a stop on any other sentence, is a false trigger.
            let says_stop = sentence.to_lowercase().contains("stop");
            let wrong: Vec<_> = hits
                .iter()
                .filter(|h| !(says_stop && h.label == emily_wake::WakeLabel::Stop))
                .collect();
            assert!(
                wrong.is_empty(),
                "false trigger: {voice} saying {sentence:?}: {wrong:?}"
            );
            if says_stop && !hits.is_empty() {
                println!("{voice}: stop heard in {sentence:?}");
            }
        }
    }
    println!("no false trigger in {total} clips");
    assert!(total > 0, "no negative clips could be synthesized");
}

#[test]
fn refractory_period_collapses_repeats_but_allows_a_later_wake() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    // Just the phrase (about a second), so two repeats fit inside one refractory window.
    let Some(clip) = common::synth("Karen", "Hey Emily.") else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);

    let gap = |secs: f32| [common::silence(0.5), clip.clone(), common::silence(secs)].concat();
    // Two wake phrases back to back: the second ends inside the 1.5 s refractory window that
    // follows the first detection (which fires about when the first phrase ends): one detection.
    let tight = [
        clip.clone(),
        common::silence(0.2),
        clip.clone(),
        common::silence(1.0),
    ]
    .concat();
    det.reset();
    let n_tight = det.scan(&tight).len();
    // The same two phrases separated by clearly more than the refractory period: two.
    let apart = [gap(REFRACTORY.as_secs_f32() + 2.5), gap(1.0)].concat();
    det.reset();
    let n_apart = det.scan(&apart).len();
    println!("tight repeat: {n_tight} detection(s); separated repeat: {n_apart}");
    assert_eq!(
        n_tight, 1,
        "repeat inside the refractory period must be ignored"
    );
    assert_eq!(n_apart, 2, "a later wake phrase must still be detected");
}

#[test]
fn detection_survives_moderate_background_noise() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let Some(clip) = common::synth("Karen", POSITIVE) else {
        return;
    };
    let rms = (clip.iter().map(|s| s * s).sum::<f32>() / clip.len() as f32).sqrt();
    // Deterministic pseudo-noise at roughly 20 dB below the speech RMS.
    let mut state = 0x2545_f491_u32;
    let noisy: Vec<f32> = clip
        .iter()
        .map(|s| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (state >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            s + n * 2.0 * rms * 0.1
        })
        .collect();
    let mut det = detector(&dir, SENSITIVITY);
    assert_eq!(det.scan(&noisy).len(), 1);
}

/// Regression test for sherpa's silence-triggered stream reset (see `ffi.rs`): on a single stream
/// a phrase whose onset lands just before the reset (every ~1.6 s of silence) is missed. The
/// detector's two staggered lanes must catch the phrase at every start time.
#[test]
fn detection_does_not_depend_on_when_the_phrase_starts() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let Some(clip) = common::synth("Karen", "Hey Emily.") else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);
    let mut missed = Vec::new();
    // 20 start times in 100 ms steps cover more than one 1.6 s reset period, after a few
    // seconds of silence so the periodic resets are running.
    for k in 0..20 {
        let lead = 4.0 + 0.1 * k as f32;
        let samples = [common::silence(lead), clip.clone(), common::silence(1.0)].concat();
        det.reset();
        if det.scan(&samples).len() != 1 {
            missed.push(lead);
        }
    }
    assert!(
        missed.is_empty(),
        "missed the phrase when it started after {missed:?} s of silence"
    );
}

/// "emily stop" and "stop emily" must come out with the Stop label for every required voice.
///
/// "hey emily stop" is also a stop phrase, but the wake line `hey emily` completes first and
/// the spotter reports only one hit per utterance, so it arrives as a Wake whose
/// [`emily_wake::Detection::end_secs`] precedes the word "stop" (the capture's pre-roll then
/// contains it). That is asserted here too, so a change in behaviour is noticed: it must be
/// detected as one or the other, never missed or doubled.
#[test]
fn stop_phrases_are_detected_with_the_stop_label() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);
    for voice in REQUIRED_VOICES {
        for text in ["Emily stop.", "Stop Emily."] {
            let Some(clip) = common::synth(voice, text) else {
                continue;
            };
            det.reset();
            let hits = det.scan(&clip);
            let labels: Vec<WakeLabel> = hits.iter().map(|h| h.label).collect();
            println!("{voice:<10} {text:<18} {labels:?}");
            assert_eq!(labels, [WakeLabel::Stop], "{voice} saying {text:?}");
        }
        let Some(clip) = common::synth(voice, "Hey Emily stop.") else {
            continue;
        };
        det.reset();
        let hits = det.scan(&clip);
        println!(
            "{voice:<10} {:<18} {:?}",
            "Hey Emily stop.",
            hits.iter().map(|h| h.label).collect::<Vec<_>>()
        );
        assert_eq!(
            hits.len(),
            1,
            "{voice}: \"hey emily stop\" must be heard once"
        );
    }
}

/// The wake phrase alone is Wake, never Stop.
#[test]
fn plain_wake_phrase_is_not_a_stop() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);
    for voice in REQUIRED_VOICES {
        let Some(clip) = common::synth(voice, POSITIVE) else {
            continue;
        };
        det.reset();
        for h in det.scan(&clip) {
            assert_eq!(h.label, WakeLabel::Wake, "{voice}");
        }
    }
}

/// The reported end of the phrase is never after the detection and, for "Hey Emily." followed
/// by silence, lands near where the voice stops, wherever in the stream it falls: sherpa's own
/// result times are only valid back to its last silence-triggered state reset (every ~1.6 s of
/// silence), which the detector corrects for.
#[test]
fn phrase_end_estimate_precedes_detection_and_tracks_the_voice() {
    let Some(dir) = common::model_dir() else {
        return;
    };
    let Some(speech) = common::synth("Karen", "Hey Emily.") else {
        return;
    };
    let mut det = detector(&dir, SENSITIVITY);
    for lead in [0.0, 0.5, 1.0, 2.0, 3.0, 6.0] {
        let clip = [common::silence(lead), speech.clone(), common::silence(1.5)].concat();
        det.reset();
        let hits = det.scan(&clip);
        assert_eq!(hits.len(), 1, "lead {lead}");
        let h = &hits[0];
        // `scan` adds 0.5 s of lead silence.
        let voice_end = 0.5 + lead + speech.len() as f32 / 16_000.0;
        println!(
            "lead {lead}: voice ends {voice_end:.2}s, phrase end est. {:.2}s, detected at {:.2}s",
            h.end_secs, h.at_secs
        );
        assert!(h.end_secs <= h.at_secs);
        assert!(
            (h.end_secs - voice_end).abs() < 0.5,
            "lead {lead}: estimate {:.2}s vs voice end {voice_end:.2}s",
            h.end_secs
        );
    }
}
