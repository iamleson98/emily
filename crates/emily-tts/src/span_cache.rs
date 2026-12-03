//! A small memory of recently spoken short spans.
//!
//! A drill says the same few things again and again: "Say it.", "Not quite.", 「あ」, 「か」.
//! Each one costs a whole synthesis call (about 265 ms before the first sample, more for a
//! Japanese span that has to wake VOICEVOX) however short it is. [`SpanCache`] keeps the audio of
//! the last few short spans, per voice, so a repeat is a copy. It is memory only, bounded in
//! entries and in bytes, and drops the span used longest ago first.

use std::collections::HashMap;

use crate::Speech;

/// Spans longer than this many characters are not remembered: they are not what repeats.
pub(crate) const MAX_SPAN_CHARS: usize = 60;
/// The most spans kept.
pub(crate) const MAX_ENTRIES: usize = 64;
/// The most audio kept, in bytes of `f32` samples (about 80 seconds at 24 kHz).
pub(crate) const MAX_BYTES: usize = 8 * 1024 * 1024;

struct Entry {
    speech: Speech,
    /// When it was last used: [`SpanCache::clock`] at the time.
    used: u64,
}

/// Recently spoken short spans, least recently used dropped first.
#[derive(Default)]
pub(crate) struct SpanCache {
    entries: HashMap<String, Entry>,
    bytes: usize,
    clock: u64,
}

/// What identifies a span's audio: the voice that speaks it and its exact text.
pub(crate) fn key(backend: &str, voice: &str, text: &str) -> String {
    format!("{backend}\u{1}{voice}\u{1}{text}")
}

fn size_of(speech: &Speech) -> usize {
    speech.samples.len() * std::mem::size_of::<f32>()
}

impl SpanCache {
    /// Is a span of `text` worth keeping at all?
    pub(crate) fn wanted(text: &str) -> bool {
        !text.trim().is_empty() && text.chars().count() <= MAX_SPAN_CHARS
    }

    /// The audio remembered under `key`, now the most recently used.
    pub(crate) fn get(&mut self, key: &str) -> Option<Speech> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        entry.used = self.clock;
        Some(entry.speech.clone())
    }

    /// Remember `speech` under `key`, dropping the least recently used until it fits. Silence
    /// and audio larger than the whole budget are not kept.
    pub(crate) fn put(&mut self, key: String, speech: &Speech) {
        let bytes = size_of(speech);
        if speech.samples.is_empty() || bytes > MAX_BYTES {
            return;
        }
        self.clock += 1;
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= size_of(&old.speech);
        }
        while self.entries.len() >= MAX_ENTRIES || self.bytes + bytes > MAX_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(gone) = self.entries.remove(&oldest) {
                self.bytes -= size_of(&gone.speech);
            }
        }
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                speech: speech.clone(),
                used: self.clock,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech(samples: usize) -> Speech {
        Speech {
            samples: vec![0.1; samples],
            sample_rate: 24_000,
        }
    }

    #[test]
    fn a_repeat_is_a_copy_and_the_voice_is_part_of_the_key() {
        let mut c = SpanCache::default();
        c.put(key("voicevox", "3", "あ"), &speech(100));
        assert_eq!(c.get(&key("voicevox", "3", "あ")), Some(speech(100)));
        assert_eq!(c.get(&key("voicevox", "8", "あ")), None, "another voice");
        assert_eq!(c.get(&key("kokoro", "3", "あ")), None, "another engine");
        assert_eq!(c.get(&key("voicevox", "3", "い")), None, "another text");
    }

    #[test]
    fn only_short_non_empty_spans_are_wanted() {
        assert!(SpanCache::wanted("Say it."));
        assert!(SpanCache::wanted(&"x".repeat(MAX_SPAN_CHARS)));
        assert!(!SpanCache::wanted(&"x".repeat(MAX_SPAN_CHARS + 1)));
        assert!(!SpanCache::wanted("  "));
    }

    #[test]
    fn the_span_used_longest_ago_goes_first() {
        let mut c = SpanCache::default();
        for i in 0..MAX_ENTRIES {
            c.put(i.to_string(), &speech(10));
        }
        assert_eq!(c.len(), MAX_ENTRIES);
        // Using "0" makes "1" the oldest.
        assert!(c.get("0").is_some());
        c.put("new".into(), &speech(10));
        assert_eq!(c.len(), MAX_ENTRIES);
        assert!(c.get("0").is_some());
        assert!(c.get("1").is_none(), "the oldest was dropped");
        assert!(c.get("new").is_some());
    }

    #[test]
    fn the_audio_kept_stays_within_its_budget() {
        let mut c = SpanCache::default();
        let big = MAX_BYTES / 4 / 3 + 1; // samples: three do not fit with a fourth
        for i in 0..4 {
            c.put(i.to_string(), &speech(big));
            assert!(c.bytes() <= MAX_BYTES, "{}", c.bytes());
        }
        assert!(c.len() <= 3);
        assert!(c.get("3").is_some(), "the newest is kept");
        // Too big for the budget at all, and silence: refused.
        c.put("huge".into(), &speech(MAX_BYTES));
        c.put("quiet".into(), &speech(0));
        assert!(c.get("huge").is_none() && c.get("quiet").is_none());
    }

    #[test]
    fn replacing_a_span_does_not_double_count_it() {
        let mut c = SpanCache::default();
        c.put("a".into(), &speech(100));
        c.put("a".into(), &speech(50));
        assert_eq!(c.len(), 1);
        assert_eq!(c.bytes(), 50 * 4);
    }
}
