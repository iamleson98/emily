//! Fixed phrases, synthesised once at warm-up.
//!
//! Tool hints ("Checking the weather."), "Sorry, I didn't catch that." and the error notices are
//! the same words every time, and they are exactly the ones that should not make the user wait.
//! [`CachedTts`] wraps the real voice: phrases added by [`CachedTts::warm_phrases`] are stored as audio
//! keyed by their exact text, and [`TextToSpeech::synthesize`] answers those from memory before
//! it ever calls the engine. The speak pipeline needs no special case: it just talks to a
//! [`TextToSpeech`].
//!
//! Memory is bounded: the phrases are a few seconds each and the cache refuses anything beyond
//! [`MAX_PHRASES`] entries or [`MAX_BYTES`] of samples.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use emily_agent::speech::sanitize_for_speech;
use emily_tts::{Speech, TextToSpeech, TtsError};

/// The most phrases kept (the fixed sentences exist once per language, plus the tool hints).
pub const MAX_PHRASES: usize = 128;
/// The most audio kept, in bytes of `f32` samples (a phrase is a few hundred KB at most; this
/// is plenty for two languages).
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
/// A single phrase longer than this many seconds is not worth caching.
const MAX_PHRASE_SECS: usize = 15;

#[derive(Default)]
struct Store {
    phrases: HashMap<String, Speech>,
    bytes: usize,
}

/// A voice that answers known phrases from memory.
pub struct CachedTts {
    inner: Arc<dyn TextToSpeech>,
    store: RwLock<Store>,
    stop_warming: AtomicBool,
}

impl CachedTts {
    /// Wrap `inner` with an empty cache.
    pub fn new(inner: Arc<dyn TextToSpeech>) -> Self {
        Self {
            inner,
            store: RwLock::new(Store::default()),
            stop_warming: AtomicBool::new(false),
        }
    }

    /// The cached audio for exactly `text`.
    pub fn cached(&self, text: &str) -> Option<Speech> {
        self.store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .phrases
            .get(text)
            .cloned()
    }

    /// Number of cached phrases.
    pub fn len(&self) -> usize {
        self.store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .phrases
            .len()
    }

    /// Bytes of audio held.
    pub fn bytes(&self) -> usize {
        self.store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes
    }

    /// Store `speech` for `text` unless it is empty, too long, or the cache is full.
    fn insert(&self, text: String, speech: Speech) -> bool {
        let bytes = speech.samples.len() * std::mem::size_of::<f32>();
        let too_long = speech.samples.len() > MAX_PHRASE_SECS * speech.sample_rate.max(1) as usize;
        if speech.samples.is_empty() || too_long {
            return false;
        }
        let mut store = self.store.write().unwrap_or_else(PoisonError::into_inner);
        if store.phrases.contains_key(&text)
            || store.phrases.len() >= MAX_PHRASES
            || store.bytes + bytes > MAX_BYTES
        {
            return false;
        }
        store.bytes += bytes;
        store.phrases.insert(text, speech);
        true
    }

    /// Synthesise and keep each of `phrases` that is not cached yet; returns how many were
    /// added. Blocking (call from `spawn_blocking`); phrases are normalised exactly as the speak
    /// pipeline does before it asks for audio, so the keys match. Stops early after
    /// [`CachedTts::cancel_warming`].
    pub fn warm_phrases<I, S>(&self, phrases: I) -> usize
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut added = 0;
        for phrase in phrases {
            if self.stop_warming.load(Ordering::Relaxed) {
                break;
            }
            let text = sanitize_for_speech(phrase.as_ref());
            if text.is_empty() || self.cached(&text).is_some() {
                continue;
            }
            match self.inner.synthesize(&text) {
                Ok(speech) => added += usize::from(self.insert(text, speech)),
                Err(e) => tracing::debug!("could not pre-synthesise a phrase: {e}"),
            }
        }
        added
    }

    /// Make a running or future [`CachedTts::warm_phrases`] return early (the voice is being replaced).
    pub fn cancel_warming(&self) {
        self.stop_warming.store(true, Ordering::Relaxed);
    }
}

impl TextToSpeech for CachedTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        if let Some(speech) = self.cached(text) {
            tracing::debug!("speaking a pre-synthesised phrase");
            return Ok(speech);
        }
        self.inner.synthesize(text)
    }

    /// Let the real voice prepare (list system voices, create backends).
    fn warm(&self) {
        self.inner.warm();
    }

    /// Start loading the real voice. Cached phrases do not need it, so they stay instant while
    /// it loads.
    fn prewarm(&self) {
        self.inner.prewarm();
    }

    fn set_idle_unload(&self, idle: std::time::Duration) {
        self.inner.set_idle_unload(idle);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Fixed-length audio per call (one second at 1 kHz by default); records calls.
    struct Fake {
        calls: Mutex<Vec<String>>,
        samples_per_call: usize,
        rate: u32,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            Self::with_audio(1000, 1000)
        }
        fn with_audio(samples_per_call: usize, rate: u32) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                samples_per_call,
                rate,
            })
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl TextToSpeech for Fake {
        fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
            self.calls.lock().unwrap().push(text.to_owned());
            if text == "fail" {
                return Err(TtsError::Synthesis("no".into()));
            }
            Ok(Speech {
                samples: vec![
                    0.5;
                    if text == "empty" {
                        0
                    } else {
                        self.samples_per_call
                    }
                ],
                sample_rate: self.rate,
            })
        }
    }

    #[test]
    fn warmed_phrases_are_served_without_calling_the_engine() {
        let fake = Fake::new();
        let tts = CachedTts::new(fake.clone());
        assert_eq!(
            tts.warm_phrases(["Checking the weather.", "Sorry, I didn't catch that."]),
            2
        );
        assert_eq!(fake.calls().len(), 2);

        let first = tts.synthesize("Checking the weather.").expect("cached");
        assert_eq!(first.samples.len(), 1000);
        assert_eq!(fake.calls().len(), 2, "no engine call for a cached phrase");

        // Anything else goes through to the engine, and is not remembered.
        tts.synthesize("Something new.").expect("engine");
        tts.synthesize("Something new.").expect("engine");
        assert_eq!(fake.calls().len(), 4);
        assert_eq!(tts.len(), 2);
    }

    #[test]
    fn keys_are_the_exact_text_after_speech_sanitising() {
        let fake = Fake::new();
        let tts = CachedTts::new(fake.clone());
        tts.warm_phrases(["Checking the **weather**."]);
        // The pipeline sanitises before it speaks, so that is the key.
        assert!(tts.cached("Checking the weather.").is_some());
        // Near misses are not served from the cache.
        assert!(tts.cached("checking the weather.").is_none());
        assert!(tts.cached("Checking the weather").is_none());
        assert!(tts.cached(" Checking the weather.").is_none());
    }

    #[test]
    fn warming_twice_or_with_duplicates_synthesises_once() {
        let fake = Fake::new();
        let tts = CachedTts::new(fake.clone());
        assert_eq!(tts.warm_phrases(["Hello.", "Hello.", "Hello."]), 1);
        assert_eq!(tts.warm_phrases(["Hello."]), 0);
        assert_eq!(fake.calls(), vec!["Hello."]);
    }

    #[test]
    fn failures_and_silence_are_not_cached() {
        let fake = Fake::new();
        let tts = CachedTts::new(fake.clone());
        assert_eq!(tts.warm_phrases(["fail", "empty", "", "   ", "Fine."]), 1);
        assert_eq!(tts.len(), 1);
        assert!(tts.cached("Fine.").is_some());
    }

    #[test]
    fn the_cache_is_bounded_in_entries_and_bytes() {
        let fake = Fake::new();
        let tts = CachedTts::new(fake.clone());
        let many: Vec<String> = (0..MAX_PHRASES + 20)
            .map(|i| format!("Phrase number {i}."))
            .collect();
        assert_eq!(tts.warm_phrases(&many), MAX_PHRASES);
        assert_eq!(tts.len(), MAX_PHRASES);
        assert!(tts.bytes() <= MAX_BYTES);
        // A full cache still speaks everything else, just not from memory.
        assert!(tts.synthesize("One more.").is_ok());

        // Large phrases hit the byte limit: 14 s at 24 kHz is 1.3 MB each.
        let tts = CachedTts::new(Fake::with_audio(14 * 24_000, 24_000));
        let phrases: Vec<String> = (0..MAX_PHRASES).map(|i| format!("Long {i}.")).collect();
        let added = tts.warm_phrases(&phrases);
        assert_eq!(added, MAX_BYTES / (14 * 24_000 * 4));
        assert!(tts.bytes() <= MAX_BYTES);

        // A phrase longer than 15 s is never cached.
        let tts = CachedTts::new(Fake::with_audio(16 * 24_000, 24_000));
        assert_eq!(tts.warm_phrases(["Too long."]), 0);
    }

    #[test]
    fn warming_can_be_cancelled() {
        let fake = Fake::new();
        let tts = CachedTts::new(fake.clone());
        tts.cancel_warming();
        assert_eq!(tts.warm_phrases(["One.", "Two."]), 0);
        assert!(fake.calls().is_empty());
    }
}
