//! `emily eval run`: transcribe every recording with the configured recogniser and score it.

use std::path::Path;

use emily_audio::{ReplayOptions, replay_endpointing};
use emily_stt::{SpeechToText, TranscribeOptions, Transcript};

use super::manifest::{Item, Manifest};
use super::report::{Eot, ItemResult};
use super::wer;

/// Everything scored in one pass.
#[derive(Debug, Default)]
pub struct Evaluation {
    /// Results in manifest order.
    pub items: Vec<ItemResult>,
    /// Ids whose WAV file is gone and were therefore not scored.
    pub missing: Vec<String>,
}

/// Score `item` given the recogniser's outcome (`Err` carries the failure message).
pub fn score(
    item: &Item,
    outcome: Result<Transcript, String>,
    audio_ms: u64,
    eot: Eot,
) -> ItemResult {
    let (hypothesis, detected, confidence, stt_ms, error) = match outcome {
        Ok(t) => (
            t.text,
            t.language,
            t.confidence,
            u64::try_from(t.elapsed.as_millis()).unwrap_or(u64::MAX),
            None,
        ),
        Err(message) => (String::new(), None, 0.0, 0, Some(message)),
    };
    let strict = wer::wer(&item.text, &hypothesis);
    ItemResult {
        id: item.id.clone(),
        text: item.text.clone(),
        lang: item.lang.clone(),
        hypothesis,
        ref_words: strict.ref_words,
        errors: strict.errors(),
        wer: strict.rate(),
        detected,
        confidence,
        stt_ms,
        audio_ms,
        eot,
        error,
    }
}

/// Transcribe and score every recorded item. `progress(done, total, result)` is called after
/// each one. Blocking: run it off the async threads.
pub fn evaluate(
    stt: &dyn SpeechToText,
    dir: &Path,
    manifest: &Manifest,
    opts: &TranscribeOptions,
    replay: &ReplayOptions,
    progress: &mut dyn FnMut(usize, usize, &ItemResult),
) -> Evaluation {
    let mut out = Evaluation::default();
    let present: Vec<&Item> = manifest
        .items
        .iter()
        .filter(|i| {
            let there = dir.join(&i.wav).is_file();
            if !there {
                out.missing.push(i.id.clone());
            }
            there
        })
        .collect();
    let total = present.len();
    for (n, item) in present.into_iter().enumerate() {
        let result = match emily_audio::read_wav_16k_mono(&dir.join(&item.wav)) {
            Err(e) => score(
                item,
                Err(format!("could not read {}: {e}", item.wav)),
                0,
                no_eot(),
            ),
            Ok(samples) => {
                let audio_ms =
                    samples.len() as u64 * 1000 / u64::from(emily_audio::STT_SAMPLE_RATE);
                let outcome = stt.transcribe(&samples, opts).map_err(|e| e.to_string());
                let r = replay_endpointing(&samples, replay);
                let eot = Eot {
                    delay_after_speech_ms: r.delay_after_last_speech_ms(),
                    delay_after_audio_ms: r.delay_after_audio_end_ms(),
                    cut_off: r.cut_off,
                };
                score(item, outcome, audio_ms, eot)
            }
        };
        progress(n + 1, total, &result);
        out.items.push(result);
    }
    out
}

fn no_eot() -> Eot {
    Eot {
        delay_after_speech_ms: None,
        delay_after_audio_ms: None,
        cut_off: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use emily_stt::SttError;

    use super::*;
    use crate::eval::manifest::Manifest;
    use crate::eval::prompts::Prompt;

    /// Answers by item order and records the options it was called with.
    struct Fake {
        answers: Mutex<Vec<Result<Transcript, SttError>>>,
        seen: Mutex<Vec<TranscribeOptions>>,
    }

    impl SpeechToText for Fake {
        fn transcribe(
            &self,
            _samples: &[f32],
            opts: &TranscribeOptions,
        ) -> Result<Transcript, SttError> {
            self.seen.lock().unwrap().push(opts.clone());
            self.answers.lock().unwrap().remove(0)
        }
    }

    fn heard(text: &str, lang: &str) -> Result<Transcript, SttError> {
        Ok(Transcript {
            text: text.into(),
            language: Some(lang.into()),
            confidence: 0.8,
            elapsed: Duration::from_millis(250),
        })
    }

    fn item_for(prompt: &Prompt) -> Item {
        Item {
            id: prompt.id.clone(),
            text: prompt.text.clone(),
            lang: prompt.lang.clone(),
            wav: format!("{}.wav", prompt.id),
            duration_ms: 0,
            speech_ms: 1,
            recorded_at: "t".into(),
        }
    }

    #[test]
    fn scoring_one_item() {
        let p = Prompt::new("What is the weather", "en");
        let r = score(
            &item_for(&p),
            heard("What was the weather?", "en").map_err(|e| e.to_string()),
            2000,
            no_eot(),
        );
        assert_eq!((r.errors, r.ref_words), (1, 4));
        assert_eq!(r.detected.as_deref(), Some("en"));
        assert_eq!(r.stt_ms, 250);
        assert_eq!(r.error, None);
    }

    #[test]
    fn a_failed_transcription_counts_every_word_as_missed() {
        let p = Prompt::new("one two three", "en");
        let r = score(&item_for(&p), Err("boom".into()), 1000, no_eot());
        assert_eq!((r.errors, r.ref_words), (3, 3));
        assert_eq!(r.wer, 1.0);
        assert_eq!(r.error.as_deref(), Some("boom"));
        assert_eq!(r.detected, None);
    }

    #[test]
    fn evaluates_wavs_through_the_recogniser_and_the_endpoint_replay() {
        let dir = tempfile::tempdir().unwrap();
        let ps = [
            Prompt::new("what is the weather", "en"),
            Prompt::new("thanks a lot", "en"),
            Prompt::new("gone", "en"),
        ];
        let mut manifest = Manifest::new("t");
        for p in &ps {
            manifest.upsert(item_for(p));
        }
        // Loud speech-like noise followed by silence, for the first two; the third has no WAV.
        let audio: Vec<f32> = (0..16_000)
            .map(|i| (i as f32 * 0.3).sin() * 0.5)
            .chain(vec![0.0; 3000])
            .collect();
        for p in &ps[..2] {
            emily_audio::write_wav(&dir.path().join(format!("{}.wav", p.id)), &audio, 16_000)
                .unwrap();
        }
        let stt = Fake {
            answers: Mutex::new(vec![
                heard("What is the weather?", "en"),
                Err(SttError::Cancelled),
            ]),
            seen: Mutex::new(Vec::new()),
        };
        let opts = TranscribeOptions {
            languages: vec!["en".into()],
            vocabulary: vec!["Nvidia".into()],
            beam_size: 5,
            ..TranscribeOptions::default()
        };
        let mut progress = Vec::new();
        let ev = evaluate(
            &stt,
            dir.path(),
            &manifest,
            &opts,
            &ReplayOptions::default(),
            &mut |done, total, r| progress.push((done, total, r.id.clone())),
        );
        assert_eq!(ev.missing, [ps[2].id.clone()]);
        assert_eq!(ev.items.len(), 2);
        assert_eq!(ev.items[0].errors, 0);
        assert_eq!(ev.items[0].audio_ms, 1187);
        assert!(ev.items[1].error.is_some());
        assert_eq!(progress.len(), 2);
        assert_eq!(progress[1].0, 2);
        assert_eq!(progress[1].1, 2);
        // The same options reach the recogniser for every item.
        let seen = stt.seen.lock().unwrap();
        assert!(seen.iter().all(|o| *o == opts));
    }
}
