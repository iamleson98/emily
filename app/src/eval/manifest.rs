//! The on-disk layout of an eval set and its manifest.
//!
//! ```text
//! <data dir>/evals/<set>/
//!     manifest.json        recorded items and any custom prompts
//!     <id>.wav             16 kHz mono 16-bit, one per recorded prompt
//!     results/<time>.json  reports written by `emily eval run --json`
//! ```
//!
//! This is personal voice data: it lives under the app data directory, never in the repo.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::prompts::Prompt;

/// Current manifest format.
pub const MANIFEST_VERSION: u32 = 1;
/// File name of the manifest inside a set directory.
pub const MANIFEST_FILE: &str = "manifest.json";

/// One recorded prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Prompt id (see [`Prompt::id`]).
    pub id: String,
    /// Reference text: what the speaker was asked to say.
    pub text: String,
    /// Language the sentence is spoken in.
    pub lang: String,
    /// WAV file name inside the set directory.
    pub wav: String,
    /// Length of the saved audio in milliseconds.
    pub duration_ms: u64,
    /// Speech detected by the VAD during the recording, in milliseconds.
    pub speech_ms: u32,
    /// When it was recorded (RFC 3339, UTC).
    pub recorded_at: String,
}

/// The index of a set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Format version.
    pub version: u32,
    /// Set name.
    pub set: String,
    /// Prompts the user added from files; kept so a later session can resume without
    /// passing `--prompts` again.
    #[serde(default)]
    pub custom_prompts: Vec<Prompt>,
    /// Recorded items in the order they were first recorded.
    #[serde(default)]
    pub items: Vec<Item>,
}

impl Manifest {
    /// An empty manifest for `set`.
    pub fn new(set: &str) -> Self {
        Self {
            version: MANIFEST_VERSION,
            set: set.to_owned(),
            custom_prompts: Vec::new(),
            items: Vec::new(),
        }
    }

    /// Load `<dir>/manifest.json`; a missing file yields an empty manifest for `set`.
    pub fn load(dir: &Path, set: &str) -> Result<Self> {
        let path = dir.join(MANIFEST_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new(set)),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
        };
        let manifest: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a valid manifest", path.display()))?;
        if manifest.version > MANIFEST_VERSION {
            bail!(
                "{} was written by a newer Emily (manifest version {})",
                path.display(),
                manifest.version
            );
        }
        Ok(manifest)
    }

    /// Write `<dir>/manifest.json` atomically (temporary file, then rename), creating `dir`.
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
        let path = dir.join(MANIFEST_FILE);
        let tmp = dir.join(format!("{MANIFEST_FILE}.part"));
        let json = serde_json::to_string_pretty(self).context("could not encode the manifest")?;
        std::fs::write(&tmp, json).with_context(|| format!("could not write {}", tmp.display()))?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("could not replace {}", path.display()))
    }

    /// The item for `id`, if recorded.
    pub fn find(&self, id: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.id == id)
    }

    /// Insert `item`, replacing an earlier recording of the same prompt in place.
    pub fn upsert(&mut self, item: Item) {
        match self.items.iter_mut().find(|i| i.id == item.id) {
            Some(slot) => *slot = item,
            None => self.items.push(item),
        }
    }

    /// Add custom prompts that are not yet known (by id).
    pub fn add_custom(&mut self, prompts: &[Prompt]) {
        for p in prompts {
            if !self.custom_prompts.iter().any(|c| c.id == p.id) {
                self.custom_prompts.push(p.clone());
            }
        }
    }

    /// Is `id` recorded, with its WAV still on disk?
    pub fn is_recorded(&self, dir: &Path, id: &str) -> bool {
        self.find(id).is_some_and(|i| dir.join(&i.wav).is_file())
    }
}

/// The prompts that still need a recording, in list order: the resume logic. With `redo`
/// everything is returned again.
pub fn pending(prompts: &[Prompt], manifest: &Manifest, dir: &Path, redo: bool) -> Vec<Prompt> {
    prompts
        .iter()
        .filter(|p| redo || !manifest.is_recorded(dir, &p.id))
        .cloned()
        .collect()
}

/// `<data dir>/evals`.
pub fn evals_dir() -> Result<PathBuf> {
    Ok(emily_core::paths::data_dir()?.join("evals"))
}

/// Check that `name` is usable as a directory name: letters, digits, `-`, `_`, `.`, not
/// starting with a dot, at most 64 characters.
pub fn validate_set_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!(
            "invalid set name {name:?}: use letters, digits, '-', '_' or '.' (up to 64 characters)"
        );
    }
    Ok(())
}

/// Directory of the set `name` under `base` (`<base>/<name>`), after validating the name.
pub fn set_dir(base: &Path, name: &str) -> Result<PathBuf> {
    validate_set_name(name)?;
    Ok(base.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(prompt: &Prompt, ms: u64) -> Item {
        Item {
            id: prompt.id.clone(),
            text: prompt.text.clone(),
            lang: prompt.lang.clone(),
            wav: format!("{}.wav", prompt.id),
            duration_ms: ms,
            speech_ms: 900,
            recorded_at: "2026-11-27T10:00:00Z".into(),
        }
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let p = Prompt::new("What's the weather like today?", "en");
        let mut m = Manifest::new("mine");
        m.add_custom(std::slice::from_ref(&p));
        m.upsert(item(&p, 2300));
        m.save(dir.path()).unwrap();
        assert!(!dir.path().join("manifest.json.part").exists());
        let back = Manifest::load(dir.path(), "mine").unwrap();
        assert_eq!(back, m);
        assert_eq!(back.items[0].text, "What's the weather like today?");
    }

    #[test]
    fn a_missing_manifest_is_empty_and_a_corrupt_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let m = Manifest::load(dir.path(), "x").unwrap();
        assert!(m.items.is_empty() && m.set == "x");
        std::fs::write(dir.path().join(MANIFEST_FILE), "{ nope").unwrap();
        let err = Manifest::load(dir.path(), "x").unwrap_err();
        assert!(format!("{err:#}").contains("not a valid manifest"));
    }

    #[test]
    fn a_newer_manifest_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{"version": 99, "set": "x"}"#,
        )
        .unwrap();
        assert!(Manifest::load(dir.path(), "x").is_err());
    }

    #[test]
    fn upsert_replaces_in_place() {
        let (a, b) = (Prompt::new("a", "en"), Prompt::new("b", "en"));
        let mut m = Manifest::new("s");
        m.upsert(item(&a, 1000));
        m.upsert(item(&b, 1000));
        m.upsert(item(&a, 5000));
        assert_eq!(m.items.len(), 2);
        assert_eq!(m.items[0].duration_ms, 5000);
        assert_eq!(m.items[1].id, b.id);
    }

    #[test]
    fn resume_skips_what_is_recorded_and_still_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let prompts = vec![
            Prompt::new("one", "en"),
            Prompt::new("two", "en"),
            Prompt::new("three", "en"),
        ];
        let mut m = Manifest::new("s");
        m.upsert(item(&prompts[0], 1000));
        m.upsert(item(&prompts[1], 1000));
        std::fs::write(dir.path().join(&m.items[0].wav), b"RIFF").unwrap();
        // "two" is in the manifest but its WAV was deleted: it must be asked for again.
        let left = pending(&prompts, &m, dir.path(), false);
        let texts: Vec<_> = left.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, ["two", "three"]);
        assert_eq!(pending(&prompts, &m, dir.path(), true).len(), 3);
    }

    #[test]
    fn custom_prompts_are_added_once() {
        let mut m = Manifest::new("s");
        let p = Prompt::new("hello", "en");
        m.add_custom(std::slice::from_ref(&p));
        m.add_custom(std::slice::from_ref(&p));
        assert_eq!(m.custom_prompts.len(), 1);
    }

    #[test]
    fn set_names_cannot_escape_the_evals_folder() {
        for bad in ["", "..", ".hidden", "a/b", "a b", "x\\y", &"z".repeat(65)] {
            assert!(validate_set_name(bad).is_err(), "{bad:?}");
        }
        for good in ["default", "my-voice_2", "v1.0"] {
            assert!(validate_set_name(good).is_ok(), "{good:?}");
        }
        let base = Path::new("/data/evals");
        assert_eq!(set_dir(base, "mine").unwrap(), base.join("mine"));
        assert!(set_dir(base, "../x").is_err());
    }
}
