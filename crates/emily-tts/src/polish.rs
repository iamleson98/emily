//! Chunk-edge polish: trim the engine's own leading/trailing silence, then add a pause that
//! matches how the chunk's text ends.
//!
//! Every engine (Kokoro, `say`, OpenAI) pads each synthesised chunk with its own silence, as if
//! it were a complete utterance. The speak pipeline synthesises a reply chunk by chunk, so with
//! raw output *every* chunk boundary sounds like a sentence end, even where the chunker had to
//! cut mid-sentence. [`finish_chunk`] removes that padding and puts back a deliberate pause:
//! long after a sentence, short after a clause, almost none after a forced cut. It is applied
//! once, in [`crate::RoutedTts`], so every engine and the cached phrases behave the same.

use crate::Speech;

/// Samples quieter than this fraction of the chunk's peak count as silence (about -40 dB).
pub const SILENCE_RELATIVE_THRESHOLD: f32 = 0.01;
/// Absolute floor for the silence threshold, so near-digital-silence output is not "amplified".
pub const SILENCE_FLOOR: f32 = 1.0e-4;
/// Silence kept before the first and after the last audible sample, in milliseconds. Keeps the
/// attack and release of the first and last sounds intact.
pub const EDGE_KEEP_MS: u32 = 15;
/// Length of the linear fade at each edge of the trimmed chunk, in milliseconds (no clicks).
pub const EDGE_FADE_MS: u32 = 6;
/// Pause appended after a chunk that ends a sentence (`. ! ? …`), in milliseconds.
pub const PAUSE_SENTENCE_MS: u32 = 180;
/// Pause appended after a chunk that ends at a clause break (`, ; :` or a dash), in milliseconds.
pub const PAUSE_CLAUSE_MS: u32 = 70;
/// Pause appended after a chunk cut with no punctuation (a forced split), in milliseconds.
pub const PAUSE_CUT_MS: u32 = 10;

const _: () = assert!(PAUSE_SENTENCE_MS > PAUSE_CLAUSE_MS && PAUSE_CLAUSE_MS > PAUSE_CUT_MS);

/// Loudness of the spoken parts that [`match_loudness`] brings a voice to (RMS of the voiced
/// 20 ms frames, dBFS). Kokoro's `af_heart` speaks at about -22; a levelled voice sits a little
/// above it, so a Japanese word in an English sentence is never the weaker part.
pub const VOICE_LEVEL_DB: f32 = -19.5;
/// [`match_loudness`] never lets a peak go above this (dBFS): no clipping.
const PEAK_LIMIT_DB: f32 = -1.0;
/// [`match_loudness`] never raises a chunk by more than this (dB), so a nearly silent chunk
/// is not blown up into noise.
const MAX_GAIN_DB: f32 = 12.0;
/// Frames quieter than this fraction of the chunk's peak are pauses, left out of the level.
const VOICED_RELATIVE: f32 = 0.05;

/// Scale `speech` so its voiced parts are as loud as [`VOICE_LEVEL_DB`], with the peak kept
/// under [`PEAK_LIMIT_DB`]. For voices that speak noticeably softer than Kokoro (VOICEVOX's
/// No.7 says a short word like 「こんにちは」 about 5 dB lower), so a Japanese word in an English
/// sentence is as easy to hear as the words around it. One gain for the whole chunk: the
/// voice's own dynamics are kept.
pub fn match_loudness(mut speech: Speech) -> Speech {
    let frame = (speech.sample_rate as usize / 50).max(1);
    let peak = speech.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak <= SILENCE_FLOOR {
        return speech;
    }
    let voiced: Vec<f32> = speech
        .samples
        .chunks(frame)
        .map(|f| f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32)
        .filter(|ms| ms.sqrt() >= peak * VOICED_RELATIVE)
        .collect();
    if voiced.is_empty() {
        return speech;
    }
    let level_db = 10.0 * (voiced.iter().sum::<f32>() / voiced.len() as f32).log10();
    let wanted = (VOICE_LEVEL_DB - level_db).min(MAX_GAIN_DB);
    let headroom = PEAK_LIMIT_DB - 20.0 * peak.log10();
    let gain = 10f32.powf(wanted.min(headroom) / 20.0);
    if (gain - 1.0).abs() > 0.01 {
        for s in &mut speech.samples {
            *s *= gain;
        }
    }
    speech
}

/// How a chunk of text ends, which decides the pause after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseKind {
    /// Ends a sentence: `. ! ? …` and their CJK forms.
    Sentence,
    /// Ends at a clause break: `, ; :`, a dash, or the CJK equivalents.
    Clause,
    /// No punctuation: the chunk was cut mid-phrase.
    Cut,
}

impl PauseKind {
    /// The pause that follows a chunk of this kind, in milliseconds.
    pub fn millis(self) -> u32 {
        match self {
            Self::Sentence => PAUSE_SENTENCE_MS,
            Self::Clause => PAUSE_CLAUSE_MS,
            Self::Cut => PAUSE_CUT_MS,
        }
    }
}

/// Classify the end of `text` (closing quotes and brackets are looked through).
pub fn pause_kind(text: &str) -> PauseKind {
    let last = text
        .trim_end()
        .trim_end_matches(['"', '\'', '”', '’', ')', ']', '}', '»', '*', '_', '`', '~'])
        .trim_end()
        .chars()
        .next_back();
    match last {
        Some('.' | '!' | '?' | '…' | '。' | '！' | '？' | '।' | '؟' | '‽') => {
            PauseKind::Sentence
        }
        Some(',' | ';' | ':' | '–' | '—' | '-' | '，' | '；' | '：' | '、') => {
            PauseKind::Clause
        }
        _ => PauseKind::Cut,
    }
}

fn ms_to_samples(ms: u32, rate: u32) -> usize {
    (u64::from(rate) * u64::from(ms) / 1000) as usize
}

/// What [`trim_silence`] removed, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trimmed {
    /// Leading silence removed (beyond the kept margin).
    pub lead_ms: u32,
    /// Trailing silence removed (beyond the kept margin).
    pub trail_ms: u32,
}

/// Remove near-silence from both ends of `speech`, keeping [`EDGE_KEEP_MS`] on each side and
/// fading the new edges over [`EDGE_FADE_MS`]. A chunk with no audible sample becomes empty.
pub fn trim_silence(speech: &Speech) -> (Speech, Trimmed) {
    let rate = speech.sample_rate.max(1);
    let peak = speech.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let threshold = (peak * SILENCE_RELATIVE_THRESHOLD).max(SILENCE_FLOOR);
    let audible = |s: &f32| s.abs() > threshold;
    let (Some(first), Some(last)) = (
        speech.samples.iter().position(audible),
        speech.samples.iter().rposition(audible),
    ) else {
        return (
            Speech {
                samples: Vec::new(),
                sample_rate: speech.sample_rate,
            },
            Trimmed::default(),
        );
    };
    let keep = ms_to_samples(EDGE_KEEP_MS, rate);
    let start = first.saturating_sub(keep);
    let end = (last + 1 + keep).min(speech.samples.len());
    let mut samples = speech.samples[start..end].to_vec();
    let fade = ms_to_samples(EDGE_FADE_MS, rate).min(samples.len() / 2);
    for i in 0..fade {
        let g = i as f32 / fade as f32;
        samples[i] *= g;
        let n = samples.len();
        samples[n - 1 - i] *= g;
    }
    let to_ms = |n: usize| (n as u64 * 1000 / u64::from(rate)) as u32;
    let trimmed = Trimmed {
        lead_ms: to_ms(start),
        trail_ms: to_ms(speech.samples.len() - end),
    };
    (
        Speech {
            samples,
            sample_rate: speech.sample_rate,
        },
        trimmed,
    )
}

/// Trim `speech` (the audio for `text`) and append the pause for how `text` ends. Empty or
/// silent audio is returned empty.
pub fn finish_chunk(speech: Speech, text: &str) -> Speech {
    if speech.samples.is_empty() {
        return speech;
    }
    let (mut out, trimmed) = trim_silence(&speech);
    if out.samples.is_empty() {
        return out;
    }
    let kind = pause_kind(text);
    let pause = ms_to_samples(kind.millis(), out.sample_rate);
    out.samples.resize(out.samples.len() + pause, 0.0);
    tracing::debug!(
        lead_trimmed_ms = trimmed.lead_ms,
        trail_trimmed_ms = trimmed.trail_ms,
        ?kind,
        pause_ms = kind.millis(),
        "chunk polished"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 24_000;

    fn tone(ms: u32) -> Vec<f32> {
        (0..ms_to_samples(ms, RATE))
            .map(|i| 0.5 * (i as f32 * 0.3).cos())
            .collect()
    }

    fn padded(lead_ms: u32, body_ms: u32, trail_ms: u32) -> Speech {
        let mut samples = vec![0.0; ms_to_samples(lead_ms, RATE)];
        samples.extend(tone(body_ms));
        samples.extend(vec![0.0; ms_to_samples(trail_ms, RATE)]);
        Speech {
            samples,
            sample_rate: RATE,
        }
    }

    fn ms(n: usize) -> u32 {
        (n as u64 * 1000 / u64::from(RATE)) as u32
    }

    /// A 220 Hz tone at `db` dBFS RMS with a quiet gap, like a word and a pause.
    fn word(db: f32) -> Speech {
        let amp = 10f32.powf(db / 20.0) * std::f32::consts::SQRT_2;
        let mut samples: Vec<f32> = (0..12_000)
            .map(|i| amp * (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / 24_000.0).sin())
            .collect();
        samples.extend(std::iter::repeat_n(0.0, 6_000));
        Speech {
            samples,
            sample_rate: 24_000,
        }
    }

    fn voiced_db(s: &Speech) -> f32 {
        let ms = s.samples[..12_000].iter().map(|x| x * x).sum::<f32>() / 12_000.0;
        10.0 * ms.log10()
    }

    #[test]
    fn a_soft_voice_is_brought_up_to_the_common_level() {
        let out = match_loudness(word(-27.0));
        assert!(
            (voiced_db(&out) - VOICE_LEVEL_DB).abs() < 0.3,
            "{}",
            voiced_db(&out)
        );
    }

    #[test]
    fn a_loud_voice_comes_down_and_the_pause_does_not_count() {
        let out = match_loudness(word(-15.0));
        assert!((voiced_db(&out) - VOICE_LEVEL_DB).abs() < 0.3);
    }

    #[test]
    fn loudness_never_clips_or_blows_up_near_silence() {
        // A spiky chunk: raising its level would push the peak over the limit.
        let mut spiky = word(-40.0);
        spiky.samples[100] = 0.5;
        let out = match_loudness(spiky);
        let peak = out.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(20.0 * peak.log10() <= PEAK_LIMIT_DB + 0.01);
        // Near silence and empty audio are left alone.
        let hiss = Speech {
            samples: vec![1.0e-5; 4_800],
            sample_rate: 24_000,
        };
        assert_eq!(match_loudness(hiss.clone()).samples, hiss.samples);
        assert!(
            match_loudness(Speech {
                samples: vec![],
                sample_rate: 24_000
            })
            .samples
            .is_empty()
        );
    }

    #[test]
    fn classifies_endings() {
        for t in [
            "Hello.",
            "Really?!",
            "Wait…",
            "He said \"stop.\"",
            "今日は晴れです。",
            "Done! ",
        ] {
            assert_eq!(pause_kind(t), PauseKind::Sentence, "{t}");
        }
        for t in [
            "First,",
            "Note:",
            "so far;",
            "and then —",
            "well -",
            "いいえ、",
        ] {
            assert_eq!(pause_kind(t), PauseKind::Clause, "{t}");
        }
        for t in ["and then we", "", "   ", "word"] {
            assert_eq!(pause_kind(t), PauseKind::Cut, "{t:?}");
        }
    }

    #[test]
    fn trims_silence_but_keeps_the_margin() {
        let (out, t) = trim_silence(&padded(300, 500, 400));
        assert!(ms(out.samples.len()).abs_diff(500 + 2 * EDGE_KEEP_MS) <= 1);
        assert!(
            (t.lead_ms as i32 - (300 - EDGE_KEEP_MS) as i32).abs() <= 1,
            "{t:?}"
        );
        assert!(
            (t.trail_ms as i32 - (400 - EDGE_KEEP_MS) as i32).abs() <= 1,
            "{t:?}"
        );
    }

    #[test]
    fn short_silence_is_left_alone() {
        let s = padded(5, 200, 5);
        let (out, _) = trim_silence(&s);
        assert_eq!(out.samples.len(), s.samples.len());
    }

    #[test]
    fn edges_are_faded_and_the_body_is_untouched() {
        let s = padded(100, 300, 100);
        let (out, _) = trim_silence(&s);
        assert!(out.samples[0].abs() < 1e-6);
        assert!(out.samples.last().copied().unwrap_or(1.0).abs() < 1e-3);
        let start = ms_to_samples(100 - EDGE_KEEP_MS, RATE);
        let mid = out.samples.len() / 2;
        assert_eq!(out.samples[mid], s.samples[start + mid]);
    }

    #[test]
    fn a_quiet_tail_below_the_threshold_is_trimmed() {
        let mut s = padded(0, 300, 0);
        s.samples
            .extend(std::iter::repeat_n(0.001, ms_to_samples(400, RATE)));
        let (out, t) = trim_silence(&s);
        assert!(t.trail_ms > 300, "{t:?}");
        assert!(ms(out.samples.len()) < 400);
    }

    #[test]
    fn appends_the_pause_for_the_ending() {
        let base = ms(trim_silence(&padded(200, 400, 200)).0.samples.len());
        for (text, pause) in [
            ("It is done.", PAUSE_SENTENCE_MS),
            ("First,", PAUSE_CLAUSE_MS),
            ("and then we", PAUSE_CUT_MS),
        ] {
            let out = finish_chunk(padded(200, 400, 200), text);
            assert_eq!(ms(out.samples.len()), base + pause, "{text}");
        }
    }

    #[test]
    fn silent_or_empty_audio_stays_empty() {
        let silent = Speech {
            samples: vec![0.0; 2400],
            sample_rate: RATE,
        };
        assert!(finish_chunk(silent, "Hello.").samples.is_empty());
        let empty = Speech {
            samples: Vec::new(),
            sample_rate: RATE,
        };
        assert!(finish_chunk(empty, "Hello.").samples.is_empty());
    }
}
