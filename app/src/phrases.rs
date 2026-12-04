//! Fixed phrases, synthesised once and remembered.
//!
//! Tool hints ("Checking the weather."), "Sorry, I didn't catch that." and the error notices are
//! the same words every time, and they are exactly the ones that should not make the user wait.
//! [`CachedTts`] wraps the real voice: phrases added by [`CachedTts::warm_phrases`] are stored as audio
//! keyed by their exact text, and [`TextToSpeech::synthesize`] answers those before it ever calls
//! the engine. The speak pipeline needs no special case: it just talks to a [`TextToSpeech`].
//!
//! Synthesising them costs minutes of CPU and loads the whole voice model, so with
//! [`CachedTts::with_disk`] the audio is also kept in the cache folder, keyed by the voice's
//! [`TextToSpeech::cache_identity`] (model, voice, speed, languages) and the text. A later launch
//! finds the files and synthesises nothing; with the files on disk the audio is not held in
//! memory either, it is read when the phrase is spoken (a few hundred KB, well under a
//! millisecond). A changed voice setting gets a new identity, so old audio is never played for
//! it, and the folders of other identities are deleted.
//!
//! Memory is bounded: the phrases are a few seconds each and the cache refuses anything beyond
//! [`MAX_PHRASES`] entries or [`MAX_BYTES`] of samples.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime};

use emily_agent::speech::sanitize_for_speech;
use emily_tts::{Speech, TextToSpeech, TtsError};

/// The most phrases kept (the fixed sentences exist once per language, plus the tool hints).
pub const MAX_PHRASES: usize = 128;
/// The most audio kept, in bytes of `f32` samples (a phrase is a few hundred KB at most; this
/// is plenty for two languages).
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Identity folders kept however old (this voice's plus the most recent others).
const KEEP_IDENTITIES: usize = 3;
/// Older unused identity folders beyond [`KEEP_IDENTITIES`] are deleted.
const STALE_AFTER: Duration = Duration::from_secs(30 * 24 * 3600);
/// File touched in an identity folder each time it is used (its mtime is the last use).
const USED_MARK: &str = ".used";
/// A single phrase longer than this many seconds is not worth caching.
const MAX_PHRASE_SECS: usize = 15;

/// Where a phrase's audio is.
enum Entry {
    /// In memory (no cache folder, or it could not be written).
    Memory(Speech),
    /// In a file of the cache folder; `bytes` is what it would take as `f32` samples.
    File { path: PathBuf, bytes: usize },
}

#[derive(Default)]
struct Store {
    phrases: HashMap<String, Entry>,
    bytes: usize,
}

/// A voice that answers known phrases from memory or from the cache folder.
pub struct CachedTts {
    inner: Arc<dyn TextToSpeech>,
    store: RwLock<Store>,
    stop_warming: AtomicBool,
    disk: Option<Disk>,
}

/// The folder holding this voice's phrases.
struct Disk {
    /// `<cache root>/<hash of the identity>`.
    dir: PathBuf,
    /// The folder of all identities (siblings of `dir`).
    root: PathBuf,
    identity: String,
    pruned: AtomicBool,
}

impl CachedTts {
    /// Wrap `inner` with an empty, memory-only cache.
    pub fn new(inner: Arc<dyn TextToSpeech>) -> Self {
        Self {
            inner,
            store: RwLock::new(Store::default()),
            stop_warming: AtomicBool::new(false),
            disk: None,
        }
    }

    /// Like [`CachedTts::new`], also remembering phrases under `root` (a folder this cache owns)
    /// when the voice has a [`TextToSpeech::cache_identity`]. Touches no file until the first
    /// [`CachedTts::warm_phrases`].
    pub fn with_disk(inner: Arc<dyn TextToSpeech>, root: Option<PathBuf>) -> Self {
        let disk = root.zip(inner.cache_identity()).map(|(root, identity)| Disk {
            dir: root.join(format!("{:016x}", fnv1a(identity.as_bytes()))),
            root,
            identity,
            pruned: AtomicBool::new(false),
        });
        Self {
            disk,
            ..Self::new(inner)
        }
    }

    /// The cached audio for exactly `text`.
    pub fn cached(&self, text: &str) -> Option<Speech> {
        let file = {
            let store = self.store.read().unwrap_or_else(PoisonError::into_inner);
            match store.phrases.get(text)? {
                Entry::Memory(speech) => return Some(speech.clone()),
                Entry::File { path, .. } => path.clone(),
            }
        };
        let disk = self.disk.as_ref()?;
        match read_phrase(&file, &disk.identity, text) {
            Some(speech) => Some(speech),
            None => {
                // Deleted or damaged since it was registered: forget it; the voice speaks the
                // phrase this time.
                tracing::debug!(file = %file.display(), "a cached phrase could not be read");
                let mut store = self.store.write().unwrap_or_else(PoisonError::into_inner);
                if let Some(Entry::File { bytes, .. }) = store.phrases.remove(text) {
                    store.bytes = store.bytes.saturating_sub(bytes);
                }
                let _ = std::fs::remove_file(&file);
                None
            }
        }
    }

    /// Number of cached phrases.
    pub fn len(&self) -> usize {
        self.store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .phrases
            .len()
    }

    /// Bytes of audio held (in memory or in the cache folder, as `f32` samples).
    pub fn bytes(&self) -> usize {
        self.store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes
    }

    /// Whether room is left for another phrase of `bytes`.
    fn has_room(&self, text: &str, bytes: usize) -> bool {
        let store = self.store.read().unwrap_or_else(PoisonError::into_inner);
        !store.phrases.contains_key(text)
            && store.phrases.len() < MAX_PHRASES
            && store.bytes + bytes <= MAX_BYTES
    }

    /// Record `entry` for `text`; false when it is already there or the cache is full.
    fn register(&self, text: String, entry: Entry, bytes: usize) -> bool {
        let mut store = self.store.write().unwrap_or_else(PoisonError::into_inner);
        if store.phrases.contains_key(&text)
            || store.phrases.len() >= MAX_PHRASES
            || store.bytes + bytes > MAX_BYTES
        {
            return false;
        }
        store.bytes += bytes;
        store.phrases.insert(text, entry);
        true
    }

    /// Store `speech` for `text` (in the cache folder when there is one) unless it is empty, too
    /// long, or the cache is full.
    fn insert(&self, text: String, speech: Speech) -> bool {
        let bytes = speech.samples.len() * std::mem::size_of::<f32>();
        let too_long = speech.samples.len() > MAX_PHRASE_SECS * speech.sample_rate.max(1) as usize;
        if speech.samples.is_empty() || too_long || !self.has_room(&text, bytes) {
            return false;
        }
        if let Some(disk) = &self.disk {
            let path = disk.file(&text);
            match write_phrase(&path, &disk.identity, &text, &speech) {
                Ok(()) => return self.register(text, Entry::File { path, bytes }, bytes),
                Err(e) => tracing::debug!("could not save a phrase to the cache: {e}"),
            }
        }
        self.register(text, Entry::Memory(speech), bytes)
    }

    /// Make sure each of `phrases` is cached: use its file when the cache folder has it,
    /// otherwise synthesise and keep it. Returns how many were added. Blocking (call from
    /// `spawn_blocking`); phrases are normalised exactly as the speak pipeline does before it asks
    /// for audio, so the keys match. Stops early after [`CachedTts::cancel_warming`].
    #[cfg(test)]
    pub fn warm_phrases<I, S>(&self, phrases: I) -> usize
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.warm_phrases_counted(phrases).0
    }

    /// [`CachedTts::warm_phrases`], returning `(added, synthesised)`: how many phrases were
    /// added and how many of those needed the engine (the rest came from the cache folder; zero
    /// means the voice model was not needed at all).
    pub fn warm_phrases_counted<I, S>(&self, phrases: I) -> (usize, usize)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        if let Some(disk) = &self.disk
            && !disk.pruned.swap(true, Ordering::Relaxed)
        {
            disk.touch();
            disk.prune_other_identities();
        }
        let (mut added, mut synthesised) = (0, 0);
        let mut finished = true;
        for phrase in phrases {
            if self.stop_warming.load(Ordering::Relaxed) {
                finished = false;
                break;
            }
            let text = sanitize_for_speech(phrase.as_ref());
            if text.is_empty() || self.store_has(&text) {
                continue;
            }
            if let Some(disk) = &self.disk {
                let path = disk.file(&text);
                if let Some(bytes) = phrase_on_disk(&path, &disk.identity, &text)
                    && self.has_room(&text, bytes)
                {
                    added += usize::from(self.register(text, Entry::File { path, bytes }, bytes));
                    continue;
                }
            }
            match self.inner.synthesize_exact(&text) {
                Ok(speech) => {
                    let kept = self.insert(text, speech);
                    added += usize::from(kept);
                    synthesised += usize::from(kept);
                }
                Err(e) => tracing::debug!("could not pre-synthesise a phrase: {e}"),
            }
        }
        if finished && let Some(disk) = &self.disk {
            disk.prune_unused(&self.store);
        }
        (added, synthesised)
    }

    fn store_has(&self, text: &str) -> bool {
        self.store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .phrases
            .contains_key(text)
    }

    /// Make a running or future [`CachedTts::warm_phrases`] return early (the voice is being replaced).
    pub fn cancel_warming(&self) {
        self.stop_warming.store(true, Ordering::Relaxed);
    }
}

impl Disk {
    /// The file for `text`: named by a hash of the identity and the text; the file itself repeats
    /// both, so a collision is caught when it is read.
    fn file(&self, text: &str) -> PathBuf {
        let mut key = self.identity.as_bytes().to_vec();
        key.push(0);
        key.extend_from_slice(text.as_bytes());
        self.dir.join(format!("{:016x}.phr", fnv1a(&key)))
    }

    /// Mark this voice's folder as used now (its `.used` file), creating it if needed.
    fn touch(&self) {
        if std::fs::create_dir_all(&self.dir).is_ok() {
            // Set the time explicitly: rewriting an already empty file leaves its time alone on
            // Windows.
            let _ = std::fs::File::create(self.dir.join(USED_MARK))
                .and_then(|mark| mark.set_modified(SystemTime::now()));
        }
    }

    /// Tidy the folders of other voice settings. Another Emily (a dev build with its own
    /// config) may share this folder, so only clearly abandoned ones go: of all identity folders
    /// the [`KEEP_IDENTITIES`] most recently used stay whatever their age, and the others are
    /// deleted once unused for [`STALE_AFTER`].
    fn prune_other_identities(&self) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let mut others: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && *p != self.dir)
            .map(|p| (last_used(&p), p))
            .collect();
        others.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
        // This folder is one of the kept ones.
        for (used, path) in others.into_iter().skip(KEEP_IDENTITIES - 1) {
            let idle = SystemTime::now().duration_since(used).unwrap_or_default();
            if idle > STALE_AFTER {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }

    /// Delete files no registered phrase uses, once there are clearly more files than phrases
    /// (a notice was reworded): keeps the folder bounded without churn.
    fn prune_unused(&self, store: &RwLock<Store>) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "phr"))
            .collect();
        if files.len() <= MAX_PHRASES {
            return;
        }
        let used: Vec<PathBuf> = store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .phrases
            .values()
            .filter_map(|e| match e {
                Entry::File { path, .. } => Some(path.clone()),
                Entry::Memory(_) => None,
            })
            .collect();
        for file in files.iter().filter(|f| !used.contains(f)) {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// When an identity folder was last used: its `.used` file, else the folder itself.
fn last_used(dir: &Path) -> SystemTime {
    [dir.join(USED_MARK), dir.to_path_buf()]
        .iter()
        .find_map(|p| std::fs::metadata(p).ok()?.modified().ok())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// 64-bit FNV-1a: stable across Rust versions and runs, unlike `DefaultHasher`.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, b| {
        (hash ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// File layout: `EMPH`, version, sample rate, sample count, identity length, text length (all
/// little-endian `u32`; the version is one byte), the identity and text bytes, then the samples
/// as little-endian `i16`.
const MAGIC: &[u8; 4] = b"EMPH";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 4 * 4;

fn write_phrase(path: &Path, identity: &str, text: &str, speech: &Speech) -> std::io::Result<()> {
    let mut data = Vec::with_capacity(
        HEADER_LEN + identity.len() + text.len() + speech.samples.len() * 2,
    );
    data.extend_from_slice(MAGIC);
    data.push(VERSION);
    for n in [
        speech.sample_rate,
        speech.samples.len() as u32,
        identity.len() as u32,
        text.len() as u32,
    ] {
        data.extend_from_slice(&n.to_le_bytes());
    }
    data.extend_from_slice(identity.as_bytes());
    data.extend_from_slice(text.as_bytes());
    for s in &speech.samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        data.extend_from_slice(&v.to_le_bytes());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Whole file or nothing: a crash mid-write must not leave a short file that parses.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, &data)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A parsed file header.
struct Header {
    rate: u32,
    samples: usize,
    /// Offset of the first sample.
    audio_at: usize,
}

/// Check `data` starts with a well-formed header for exactly `identity` and `text`, and holds all
/// the samples it announces.
fn parse_header(data: &[u8], identity: &str, text: &str) -> Option<Header> {
    if data.len() < HEADER_LEN || &data[..4] != MAGIC || data[4] != VERSION {
        return None;
    }
    let word = |i: usize| {
        let at = 5 + 4 * i;
        u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize
    };
    let (rate, samples, id_len, text_len) = (word(0), word(1), word(2), word(3));
    let audio_at = HEADER_LEN.checked_add(id_len)?.checked_add(text_len)?;
    if id_len != identity.len()
        || text_len != text.len()
        || data.len() != audio_at.checked_add(samples.checked_mul(2)?)?
        || &data[HEADER_LEN..HEADER_LEN + id_len] != identity.as_bytes()
        || &data[HEADER_LEN + id_len..audio_at] != text.as_bytes()
    {
        return None;
    }
    Some(Header {
        rate: u32::try_from(rate).ok()?,
        samples,
        audio_at,
    })
}

/// The audio in `path`, if it is a valid file for exactly `identity` and `text`.
fn read_phrase(path: &Path, identity: &str, text: &str) -> Option<Speech> {
    let data = std::fs::read(path).ok()?;
    let header = parse_header(&data, identity, text)?;
    let samples = data[header.audio_at..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32767.0)
        .collect::<Vec<_>>();
    debug_assert_eq!(samples.len(), header.samples);
    (!samples.is_empty()).then_some(Speech {
        samples,
        sample_rate: header.rate,
    })
}

/// Whether `path` holds a valid file for `identity` and `text`; returns its size as `f32`
/// samples. Reads the whole file (a few hundred KB) so a damaged one is replaced at warm-up, not
/// discovered while speaking.
fn phrase_on_disk(path: &Path, identity: &str, text: &str) -> Option<usize> {
    let data = std::fs::read(path).ok()?;
    let header = parse_header(&data, identity, text)?;
    (header.samples > 0).then_some(header.samples * std::mem::size_of::<f32>())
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

    fn synthesize_exact(&self, text: &str) -> Result<Speech, TtsError> {
        self.inner.synthesize_exact(text)
    }

    fn cache_identity(&self) -> Option<String> {
        self.inner.cache_identity()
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
        identity: Option<String>,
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
                identity: None,
            })
        }
        /// A voice whose audio may be remembered on disk under `identity`.
        fn with_identity(identity: &str) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                samples_per_call: 1000,
                rate: 24_000,
                identity: Some(identity.to_owned()),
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

        /// A voice that has to substitute another one for "fallback ..." sentences: `synthesize`
        /// speaks them anyway, `synthesize_exact` refuses.
        fn synthesize_exact(&self, text: &str) -> Result<Speech, TtsError> {
            if text.starts_with("fallback") {
                self.calls.lock().unwrap().push(format!("exact:{text}"));
                return Err(TtsError::Unavailable("no such voice".into()));
            }
            self.synthesize(text)
        }

        fn cache_identity(&self) -> Option<String> {
            self.identity.clone()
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

    const PHRASES: [&str; 3] = [
        "Checking the weather.",
        "Sorry, I didn't catch that.",
        "Still working on it.",
    ];

    fn files_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, |d| {
            d.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "phr"))
                .count()
        })
    }

    /// The one identity folder under `root`.
    fn identity_dir(root: &Path) -> PathBuf {
        let dirs: Vec<_> = std::fs::read_dir(root)
            .expect("cache root")
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        dirs[0].clone()
    }

    #[test]
    fn the_file_name_hash_is_stable() {
        // FNV-1a test vectors: file names must not change between Rust versions or runs.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn a_second_launch_finds_the_phrases_on_disk_and_synthesises_nothing() {
        let root = tempfile::tempdir().expect("dir");
        let first = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(first.clone(), Some(root.path().to_owned()));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 3), "cold cache");
        assert_eq!(first.calls().len(), 3);
        assert_eq!(files_in(&identity_dir(root.path())), 3);

        // A new process: new engine, same cache folder.
        let second = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(second.clone(), Some(root.path().to_owned()));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 0), "warm cache");
        assert!(second.calls().is_empty(), "the voice was not needed");
        assert_eq!(tts.len(), 3);
        assert_eq!(tts.bytes(), 3 * 1000 * 4);

        // The audio is read from the file when spoken, and matches what was synthesised.
        let said = tts.synthesize("Checking the weather.").expect("from disk");
        assert_eq!(said.sample_rate, 24_000);
        assert_eq!(said.samples.len(), 1000);
        assert!(said.samples.iter().all(|s| (s - 0.5).abs() < 1e-3));
        assert!(second.calls().is_empty());
        // The audio stays on disk: nothing is held in memory.
        let store = tts.store.read().unwrap();
        assert!(
            store
                .phrases
                .values()
                .all(|e| matches!(e, Entry::File { .. }))
        );
    }

    /// Make `dir` look last used `days` days ago.
    fn age(dir: &Path, days: u64) {
        let when = SystemTime::now() - Duration::from_secs(days * 24 * 3600);
        std::fs::create_dir_all(dir).expect("dir");
        let mark = dir.join(USED_MARK);
        std::fs::write(&mark, b"").expect("mark");
        std::fs::File::options()
            .write(true)
            .open(&mark)
            .expect("open")
            .set_modified(when)
            .expect("set mtime");
    }

    #[test]
    fn a_changed_voice_does_not_play_old_audio() {
        let root = tempfile::tempdir().expect("dir");
        let a = Fake::with_identity("voice-a");
        CachedTts::with_disk(a, Some(root.path().to_owned())).warm_phrases(PHRASES);

        let b = Fake::with_identity("voice-b");
        let tts = CachedTts::with_disk(b.clone(), Some(root.path().to_owned()));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 3), "different voice");
        assert_eq!(b.calls().len(), 3);
    }

    #[test]
    fn another_process_with_another_voice_does_not_delete_this_ones_folder() {
        let root = tempfile::tempdir().expect("dir");
        let main = Fake::with_identity("voice-a");
        CachedTts::with_disk(main, Some(root.path().to_owned())).warm_phrases(PHRASES);
        let main_dir = identity_dir(root.path());
        // A dev run with another config starts, warms and exits.
        CachedTts::with_disk(Fake::with_identity("voice-b"), Some(root.path().to_owned()))
            .warm_phrases(PHRASES);
        assert!(main_dir.is_dir(), "kept");
        assert_eq!(files_in(&main_dir), 3);
        // The main app restarts and still finds everything.
        let again = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(again.clone(), Some(root.path().to_owned()));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 0));
    }

    #[test]
    fn only_abandoned_identity_folders_beyond_the_three_newest_are_deleted() {
        let root = tempfile::tempdir().expect("dir");
        let old = |name: &str, days: u64| {
            let d = root.path().join(name);
            age(&d, days);
            d
        };
        let (week, month_1, month_2, ancient, ancient_2, fresh_4th) = (
            old("week", 7),
            old("m1", 31),
            old("m2", 45),
            old("ancient", 400),
            old("ancient2", 500),
            old("fresh4", 1),
        );
        let tts = CachedTts::with_disk(
            Fake::with_identity("voice-now"),
            Some(root.path().to_owned()),
        );
        tts.warm_phrases(PHRASES);
        let mine = identity_dir_of(&tts);
        // Newest first: mine (now), fresh4 (1 d), week (7 d) are the three kept; of the rest
        // only those older than 30 days go.
        assert!(mine.is_dir() && fresh_4th.is_dir() && week.is_dir());
        assert!(!month_1.exists() && !month_2.exists());
        assert!(!ancient.exists() && !ancient_2.exists());
    }

    #[test]
    fn recent_folders_beyond_three_are_kept_until_they_are_old() {
        let root = tempfile::tempdir().expect("dir");
        for (i, name) in ["a", "b", "c", "d"].iter().enumerate() {
            age(&root.path().join(name), i as u64 + 1);
        }
        let tts = CachedTts::with_disk(Fake::with_identity("x"), Some(root.path().to_owned()));
        tts.warm_phrases(PHRASES);
        for name in ["a", "b", "c", "d"] {
            assert!(root.path().join(name).is_dir(), "{name} is under 30 days old");
        }
    }

    #[test]
    fn using_a_folder_marks_it_as_used() {
        let root = tempfile::tempdir().expect("dir");
        let tts = CachedTts::with_disk(Fake::with_identity("x"), Some(root.path().to_owned()));
        let dir = identity_dir_of(&tts);
        age(&dir, 40);
        tts.warm_phrases(PHRASES);
        let idle = SystemTime::now()
            .duration_since(last_used(&dir))
            .unwrap_or_default();
        assert!(idle < Duration::from_secs(60), "{idle:?}");
    }

    fn identity_dir_of(tts: &CachedTts) -> PathBuf {
        tts.disk.as_ref().expect("disk").dir.clone()
    }

    #[test]
    fn a_stand_in_voice_is_neither_saved_nor_cached() {
        let root = tempfile::tempdir().expect("dir");
        let fake = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(fake.clone(), Some(root.path().to_owned()));
        assert_eq!(
            tts.warm_phrases_counted(["Fine.", "fallback sentence."]),
            (1, 1)
        );
        assert_eq!(files_in(&identity_dir(root.path())), 1);
        assert!(tts.cached("fallback sentence.").is_none());
        // The next launch tries the real voice again instead of replaying the stand-in.
        let again = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(again.clone(), Some(root.path().to_owned()));
        assert_eq!(
            tts.warm_phrases_counted(["Fine.", "fallback sentence."]),
            (1, 0)
        );
        assert!(again.calls().contains(&"exact:fallback sentence.".to_string()));
        // Speaking it live still works (through the fallback).
        assert!(tts.synthesize("fallback sentence.").is_ok());
        assert!(tts.cached("fallback sentence.").is_none());
    }

    #[test]
    fn the_same_text_gets_a_different_file_per_identity_and_per_text() {
        let root = tempfile::tempdir().expect("dir");
        let disk = |id: &str| {
            CachedTts::with_disk(Fake::with_identity(id), Some(root.path().to_owned()))
                .disk
                .expect("disk")
        };
        let (a, b) = (disk("voice-a"), disk("voice-b"));
        assert_ne!(a.file("Hello."), b.file("Hello."));
        assert_ne!(a.file("Hello."), a.file("Hello!"));
        assert_eq!(a.file("Hello."), disk("voice-a").file("Hello."), "stable");
    }

    #[test]
    fn a_voice_without_an_identity_never_touches_the_disk() {
        let root = tempfile::tempdir().expect("dir");
        let fake = Fake::new();
        let tts = CachedTts::with_disk(fake.clone(), Some(root.path().to_owned()));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 3));
        assert_eq!(files_in(root.path()), 0);
        assert!(tts.cached("Still working on it.").is_some(), "kept in memory");
        // And no cache folder at all is the same.
        let tts = CachedTts::with_disk(Fake::with_identity("x"), None);
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 3));
    }

    #[test]
    fn a_damaged_or_foreign_file_is_replaced_not_played() {
        let root = tempfile::tempdir().expect("dir");
        let fake = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(fake.clone(), Some(root.path().to_owned()));
        tts.warm_phrases(PHRASES);
        let dir = identity_dir(root.path());
        let weather = tts.disk.as_ref().expect("disk").file("Checking the weather.");
        let other = tts.disk.as_ref().expect("disk").file("Still working on it.");

        // Truncated file (a crash while writing, a full disk).
        let whole = std::fs::read(&weather).expect("read");
        std::fs::write(&weather, &whole[..whole.len() - 7]).expect("truncate");
        // A file for a different phrase in this phrase's place (a hash collision).
        std::fs::copy(&other, dir.join("copy.tmp")).expect("copy");
        assert!(read_phrase(&dir.join("copy.tmp"), "voice-a", "Checking the weather.").is_none());
        assert!(read_phrase(&weather, "voice-a", "Checking the weather.").is_none());
        // Noise.
        std::fs::write(dir.join("noise.phr"), b"EMPH").expect("noise");
        assert!(read_phrase(&dir.join("noise.phr"), "voice-a", "x").is_none());

        // A new launch re-synthesises only the damaged phrase.
        let again = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(again.clone(), Some(root.path().to_owned()));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 1));
        assert_eq!(again.calls(), vec!["Checking the weather."]);
        assert!(read_phrase(&weather, "voice-a", "Checking the weather.").is_some());
    }

    #[test]
    fn a_file_deleted_while_running_falls_back_to_the_voice() {
        let root = tempfile::tempdir().expect("dir");
        let fake = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(fake.clone(), Some(root.path().to_owned()));
        tts.warm_phrases(["Hello."]);
        std::fs::remove_dir_all(identity_dir(root.path())).expect("clear cache");
        let before = fake.calls().len();
        assert!(tts.synthesize("Hello.").is_ok(), "the voice speaks it");
        assert_eq!(fake.calls().len(), before + 1);
        assert_eq!(tts.len(), 0, "forgotten");
        assert_eq!(tts.bytes(), 0);
    }

    #[test]
    fn an_unwritable_cache_folder_keeps_phrases_in_memory() {
        let root = tempfile::tempdir().expect("dir");
        // A file where the folder should be: every write fails.
        let blocked = root.path().join("blocked");
        std::fs::write(&blocked, b"x").expect("file");
        let fake = Fake::with_identity("voice-a");
        let tts = CachedTts::with_disk(fake.clone(), Some(blocked));
        assert_eq!(tts.warm_phrases_counted(PHRASES), (3, 3));
        assert!(tts.cached("Still working on it.").is_some());
    }

    #[test]
    fn audio_survives_the_file_format() {
        let root = tempfile::tempdir().expect("dir");
        let path = root.path().join("p.phr");
        let samples: Vec<f32> = (0..500).map(|i| (i as f32 / 250.0 - 1.0) * 0.9).collect();
        let speech = Speech {
            samples: samples.clone(),
            sample_rate: 22_050,
        };
        write_phrase(&path, "id", "Text.", &speech).expect("write");
        let back = read_phrase(&path, "id", "Text.").expect("read");
        assert_eq!(back.sample_rate, 22_050);
        assert_eq!(back.samples.len(), samples.len());
        assert!(back.samples.iter().zip(&samples).all(|(a, b)| (a - b).abs() < 1e-4));
        assert!(read_phrase(&path, "other-id", "Text.").is_none());
        assert!(read_phrase(&path, "id", "Other.").is_none());
        assert_eq!(phrase_on_disk(&path, "id", "Text."), Some(500 * 4));
    }
}
