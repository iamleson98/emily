//! The on-disk memory store: one markdown file per memory, mirrored in memory for fast reads.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chrono::{DateTime, Utc};
use regex::Regex;

use crate::bm25::Bm25Index;
use crate::error::MemoryError;
use crate::frontmatter::{memory_from_markdown, memory_to_markdown};
use crate::model::{Memory, MemoryDraft, MemoryKind};

/// Longest slug id, in characters.
const MAX_SLUG_LEN: usize = 60;
/// Memory content is truncated to about this many characters in prompt blocks.
const PROMPT_CONTENT_CHARS: usize = 200;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Thread-safe memory store. Reads are served from an in-memory map; every write goes to disk
/// atomically (temp file in the same directory, then rename) before the map is updated.
#[derive(Debug)]
pub struct MemoryStore {
    dir: PathBuf,
    inner: RwLock<BTreeMap<String, Memory>>,
}

impl MemoryStore {
    /// Open (creating if needed) the store directory and load every `*.md` file in it.
    /// Malformed files are logged and skipped; they are never overwritten or deleted.
    pub fn open(dir: &Path) -> Result<Self, MemoryError> {
        std::fs::create_dir_all(dir).map_err(|e| MemoryError::io(dir, e))?;
        let mut map = BTreeMap::new();
        let entries = std::fs::read_dir(dir).map_err(|e| MemoryError::io(dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| MemoryError::io(dir, e))?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") || !path.is_file() {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if id.starts_with('.') {
                continue;
            }
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "skipping unreadable memory file");
                    continue;
                }
            };
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| now());
            match memory_from_markdown(&id, &text, mtime) {
                Ok(m) => {
                    map.insert(id, m);
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "skipping malformed memory file");
                }
            }
        }
        tracing::debug!(count = map.len(), dir = %dir.display(), "memory store opened");
        Ok(Self {
            dir: dir.to_path_buf(),
            inner: RwLock::new(map),
        })
    }

    fn read(&self) -> RwLockReadGuard<'_, BTreeMap<String, Memory>> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, BTreeMap<String, Memory>> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every memory, most recently updated first.
    pub fn all(&self) -> Vec<Memory> {
        let mut v: Vec<Memory> = self.read().values().cloned().collect();
        v.sort_by(|a, b| {
            b.updated
                .cmp(&a.updated)
                .then(b.created.cmp(&a.created))
                .then(a.id.cmp(&b.id))
        });
        v
    }

    /// Look up one memory by id.
    pub fn get(&self, id: &str) -> Option<Memory> {
        self.read().get(id).cloned()
    }

    /// Find a memory whose title equals `title` after normalization.
    pub fn find_by_title(&self, title: &str) -> Option<Memory> {
        let key = normalize_title(title);
        if key.is_empty() {
            return None;
        }
        self.read()
            .values()
            .find(|m| normalize_title(&m.title) == key)
            .cloned()
    }

    /// Create or update a memory.
    ///
    /// With `id: None` a new memory is created (slug id from the title, made unique) unless one
    /// with the same normalized title already exists, in which case that one is updated
    /// (staying pinned if it was). With `id: Some(..)` that memory is updated in place.
    ///
    /// Titles and content are trimmed; empty values and secret-looking text are rejected.
    pub fn upsert(&self, draft: MemoryDraft) -> Result<Memory, MemoryError> {
        let title = collapse_whitespace(&draft.title);
        let content = draft.content.trim().to_string();
        if title.is_empty() {
            return Err(MemoryError::EmptyTitle);
        }
        if content.is_empty() {
            return Err(MemoryError::EmptyContent);
        }
        if looks_secret(&title) || looks_secret(&content) {
            return Err(MemoryError::LooksSecret);
        }

        let mut map = self.write();
        let (existing, pinned) = match &draft.id {
            Some(id) => match map.get(id) {
                Some(m) => (Some(m.clone()), draft.pinned),
                None => return Err(MemoryError::NotFound(id.clone())),
            },
            None => {
                let key = normalize_title(&title);
                let found = (!key.is_empty())
                    .then(|| {
                        map.values()
                            .find(|m| normalize_title(&m.title) == key)
                            .cloned()
                    })
                    .flatten();
                let pinned = draft.pinned || found.as_ref().is_some_and(|m| m.pinned);
                (found, pinned)
            }
        };
        let now = now();
        let memory = match existing {
            Some(old) => Memory {
                id: old.id,
                title,
                kind: draft.kind,
                content,
                pinned,
                created: old.created,
                updated: now,
            },
            None => Memory {
                id: unique_slug(&title, &map),
                title,
                kind: draft.kind,
                content,
                pinned,
                created: now,
                updated: now,
            },
        };
        self.write_file(&memory)?;
        map.insert(memory.id.clone(), memory.clone());
        Ok(memory)
    }

    /// Delete a memory and its file. Returns whether it existed.
    pub fn delete(&self, id: &str) -> Result<bool, MemoryError> {
        let mut map = self.write();
        if !map.contains_key(id) {
            return Ok(false);
        }
        let path = self.file_path(id);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(MemoryError::io(&path, e)),
        }
        map.remove(id);
        Ok(true)
    }

    /// BM25 search over titles and content; only memories with a positive score are returned,
    /// best first.
    pub fn search(&self, query: &str, limit: usize) -> Vec<(Memory, f32)> {
        let memories = self.all();
        let index = Bm25Index::new(
            memories
                .iter()
                .map(|m| format!("{0} {0} {1}", m.title, m.content)),
        );
        index
            .rank(query, limit)
            .into_iter()
            .filter_map(|(i, score)| memories.get(i).map(|m| (m.clone(), score)))
            .collect()
    }

    /// A compact, deterministic block for the system prompt.
    ///
    /// Order: pinned memories, then Profile/Preference memories, then everything else; each
    /// group newest-updated first. Lines look like `- [id] title: content` (content cut to about
    /// 200 characters). Lines are added until `budget_chars` would be exceeded; a final line
    /// reports how many memories were left out. Empty string when there are no memories.
    pub fn prompt_block(&self, budget_chars: usize) -> String {
        let mut memories = self.all(); // newest first; sort below is stable
        memories.sort_by_key(|m| match (m.pinned, m.kind) {
            (true, _) => 0,
            (false, MemoryKind::Profile | MemoryKind::Preference) => 1,
            _ => 2,
        });
        let mut out = String::new();
        let mut used = 0usize;
        let mut shown = 0usize;
        for m in &memories {
            let line = format_line(m);
            let cost = line.chars().count() + 1;
            if used + cost > budget_chars {
                break;
            }
            out.push_str(&line);
            out.push('\n');
            used += cost;
            shown += 1;
        }
        let omitted = memories.len() - shown;
        if omitted > 0 {
            let noun = if omitted == 1 { "memory" } else { "memories" };
            out.push_str(&format!(
                "({omitted} more {noun} not shown; use the recall tool to search them)\n"
            ));
        }
        out.trim_end().to_string()
    }

    /// Up to `limit` memories relevant to `query` whose ids are not in `prompt_block_ids`,
    /// formatted like [`prompt_block`](Self::prompt_block). Empty string if none match.
    pub fn relevant_block(
        &self,
        query: &str,
        prompt_block_ids: &HashSet<String>,
        limit: usize,
    ) -> String {
        if limit == 0 {
            return String::new();
        }
        let hits = self.search(query, usize::MAX);
        hits.iter()
            .filter(|(m, _)| !prompt_block_ids.contains(&m.id))
            .take(limit)
            .map(|(m, _)| format_line(m))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn file_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.md"))
    }

    /// Atomically write a memory file: temp file in the same directory, then rename.
    fn write_file(&self, m: &Memory) -> Result<(), MemoryError> {
        let target = self.file_path(&m.id);
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!(".{}.{}-{}.tmp", m.id, std::process::id(), n));
        let result = (|| {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(memory_to_markdown(m).as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &target)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(MemoryError::io(&target, e));
        }
        Ok(())
    }
}

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap_or_else(Utc::now)
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Title key for deduplication: lowercase alphanumerics only, so case, whitespace and
/// punctuation differences are ignored.
fn normalize_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Lowercase-ASCII, hyphen-separated slug of at most 60 characters.
fn slugify(title: &str) -> String {
    let mut slug = String::new();
    let mut pending_hyphen = false;
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_hyphen && !slug.is_empty() {
                slug.push('-');
            }
            pending_hyphen = false;
            slug.push(c.to_ascii_lowercase());
        } else {
            pending_hyphen = true;
        }
    }
    slug.truncate(MAX_SLUG_LEN);
    let trimmed = slug.trim_end_matches('-');
    if trimmed.is_empty() {
        "memory".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unique_slug(title: &str, existing: &BTreeMap<String, Memory>) -> String {
    let base = slugify(title);
    if !existing.contains_key(&base) {
        return base;
    }
    (2u32..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !existing.contains_key(candidate))
        .unwrap_or(base)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// `- [id] title: content` with content flattened to one line and truncated.
fn format_line(m: &Memory) -> String {
    let content = truncate_chars(&collapse_whitespace(&m.content), PROMPT_CONTENT_CHARS);
    format!("- [{}] {}: {}", m.id, m.title, content)
}

static SECRET_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\bsk-[A-Za-z0-9_\-]{16,}",
        r"\bAKIA[0-9A-Z]{16}\b",
        r"\bgh[pousr]_[A-Za-z0-9]{30,}",
        r"\bxox[baprs]-[A-Za-z0-9\-]{10,}",
        r"\bAIza[0-9A-Za-z_\-]{30,}",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
        r"\b[0-9a-fA-F]{32,}\b",
    ]
    .iter()
    .filter_map(|p| Regex::new(p).ok())
    .collect()
});

static LONG_TOKEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/_\-]{33,}={0,2}").ok());

/// Heuristic secret detector: common API-key shapes, long hex strings, and long base64-like
/// tokens that mix upper case, lower case and digits.
pub fn looks_secret(text: &str) -> bool {
    if SECRET_PATTERNS.iter().any(|re| re.is_match(text)) {
        return true;
    }
    LONG_TOKEN.as_ref().is_some_and(|re| {
        re.find_iter(text).any(|m| {
            let s = m.as_str();
            s.chars().any(|c| c.is_ascii_digit())
                && s.chars().any(|c| c.is_ascii_uppercase())
                && s.chars().any(|c| c.is_ascii_lowercase())
        })
    })
}

/// Replace every substring that [`looks_secret`] would flag with `[redacted]`.
pub fn redact_secrets(text: &str) -> String {
    let mut out = text.to_string();
    for re in SECRET_PATTERNS.iter() {
        out = re.replace_all(&out, "[redacted]").into_owned();
    }
    if let Some(re) = LONG_TOKEN.as_ref() {
        out = re
            .replace_all(&out, |caps: &regex::Captures| {
                let s = &caps[0];
                let mixed = s.chars().any(|c| c.is_ascii_digit())
                    && s.chars().any(|c| c.is_ascii_uppercase())
                    && s.chars().any(|c| c.is_ascii_lowercase());
                if mixed {
                    "[redacted]".to_string()
                } else {
                    s.to_string()
                }
            })
            .into_owned();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn draft(title: &str, kind: MemoryKind, content: &str) -> MemoryDraft {
        MemoryDraft {
            id: None,
            title: title.into(),
            kind,
            content: content.into(),
            pinned: false,
        }
    }

    fn open() -> (TempDir, MemoryStore) {
        let dir = TempDir::new();
        let store = MemoryStore::open(&dir.path().join("memory")).unwrap();
        (dir, store)
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("Prefers Metric Units!"), "prefers-metric-units");
        assert_eq!(slugify("  --Hello,   World--  "), "hello-world");
        assert_eq!(slugify("Tôi thích phở"), "t-i-th-ch-ph");
        assert_eq!(slugify("???"), "memory");
        let long = slugify(&"word ".repeat(40));
        assert!(long.len() <= 60 && !long.ends_with('-'));
    }

    #[test]
    fn unique_ids_get_numeric_suffix() {
        let (_d, store) = open();
        // Genuinely different titles that share a slug: non-ASCII letters vanish from slugs
        // but not from dedupe keys.
        let a = store
            .upsert(draft("Café", MemoryKind::Fact, "one"))
            .unwrap();
        let b = store
            .upsert(draft("Cafè", MemoryKind::Fact, "two"))
            .unwrap();
        let c = store
            .upsert(draft("Caf!!", MemoryKind::Fact, "three"))
            .unwrap();
        assert_eq!(a.id, "caf");
        assert_eq!(b.id, "caf-2");
        assert_eq!(c.id, "caf-3");
    }

    #[test]
    fn dedupes_on_normalized_title() {
        let (_d, store) = open();
        let first = store
            .upsert(draft(
                "Prefers metric units",
                MemoryKind::Preference,
                "Celsius",
            ))
            .unwrap();
        let mut again = draft(
            "  prefers   METRIC units!! ",
            MemoryKind::Preference,
            "Celsius and km",
        );
        again.pinned = true;
        let second = store.upsert(again).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(second.created, first.created);
        assert_eq!(second.content, "Celsius and km");
        assert!(second.pinned);
        assert_eq!(store.all().len(), 1);
        // A later unpinned merge keeps the pin.
        let third = store
            .upsert(draft("prefers metric units", MemoryKind::Preference, "x"))
            .unwrap();
        assert!(third.pinned);
    }

    #[test]
    fn update_by_id_and_not_found() {
        let (_d, store) = open();
        let m = store
            .upsert(draft(
                "Project Javis",
                MemoryKind::Project,
                "Voice assistant",
            ))
            .unwrap();
        let mut d = draft(
            "Project Javis",
            MemoryKind::Project,
            "Voice assistant in Rust",
        );
        d.id = Some(m.id.clone());
        let updated = store.upsert(d).unwrap();
        assert_eq!(updated.id, m.id);
        assert_eq!(store.get(&m.id).unwrap().content, "Voice assistant in Rust");
        let mut missing = draft("Zzz", MemoryKind::Fact, "x");
        missing.id = Some("nope".into());
        assert!(matches!(
            store.upsert(missing),
            Err(MemoryError::NotFound(_))
        ));
    }

    #[test]
    fn trims_and_rejects_empty() {
        let (_d, store) = open();
        let m = store
            .upsert(draft("  Title \n here ", MemoryKind::Fact, "  body \n"))
            .unwrap();
        assert_eq!(m.title, "Title here");
        assert_eq!(m.content, "body");
        assert!(matches!(
            store.upsert(draft("  ", MemoryKind::Fact, "x")),
            Err(MemoryError::EmptyTitle)
        ));
        assert!(matches!(
            store.upsert(draft("t", MemoryKind::Fact, " \n ")),
            Err(MemoryError::EmptyContent)
        ));
    }

    #[test]
    fn rejects_secrets() {
        let (_d, store) = open();
        let secrets = [
            "my key is sk-abcdefghijklmnopqrstuvwxyz123456",
            "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
            "aws AKIAIOSFODNN7EXAMPLE here",
            "token 0123456789abcdef0123456789abcdef01234567",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY12345678",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        ];
        for s in secrets {
            assert!(
                matches!(
                    store.upsert(draft("Credentials", MemoryKind::Fact, s)),
                    Err(MemoryError::LooksSecret)
                ),
                "should reject: {s}"
            );
        }
        assert!(matches!(
            store.upsert(draft(
                "sk-abcdefghijklmnopqrstuvwxyz123456",
                MemoryKind::Fact,
                "x"
            )),
            Err(MemoryError::LooksSecret)
        ));
        for ok in [
            "Lives in Ho Chi Minh City and likes pho",
            "Works on the internationalization-and-localization-pipeline-for-everything project",
            "Repo at /Users/me/Documents/some/very/long/path/to/the/project/directory",
        ] {
            assert!(!looks_secret(ok), "should accept: {ok}");
        }
        assert!(store.all().is_empty());
    }

    #[test]
    fn persists_and_reloads_skipping_malformed() {
        let dir = TempDir::new();
        let mdir = dir.path().join("memory");
        let store = MemoryStore::open(&mdir).unwrap();
        let m = store
            .upsert(draft(
                "Likes pho",
                MemoryKind::Preference,
                "Especially bún bò",
            ))
            .unwrap();
        std::fs::write(mdir.join("broken.md"), "no header at all").unwrap();
        std::fs::write(mdir.join("notes.txt"), "ignored").unwrap();
        std::fs::write(mdir.join(".stale.tmp"), "ignored").unwrap();
        let reopened = MemoryStore::open(&mdir).unwrap();
        assert_eq!(reopened.all(), vec![m.clone()]);
        assert!(mdir.join("broken.md").exists());
        assert!(reopened.delete(&m.id).unwrap());
        assert!(!reopened.delete(&m.id).unwrap());
        assert!(!mdir.join(format!("{}.md", m.id)).exists());
        // no temp files left behind
        let leftovers = std::fs::read_dir(&mdir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 1); // only the hand-made .stale.tmp
    }

    #[test]
    fn hand_edited_file_is_picked_up() {
        let dir = TempDir::new();
        let mdir = dir.path().join("memory");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(
            mdir.join("mine.md"),
            "---\ntitle: Hand written\n---\nHello there\n",
        )
        .unwrap();
        let store = MemoryStore::open(&mdir).unwrap();
        let m = store.get("mine").unwrap();
        assert_eq!(m.title, "Hand written");
        assert_eq!(m.kind, MemoryKind::Fact);
    }

    fn put(
        store: &MemoryStore,
        title: &str,
        kind: MemoryKind,
        content: &str,
        pinned: bool,
    ) -> Memory {
        let mut d = draft(title, kind, content);
        d.pinned = pinned;
        store.upsert(d).unwrap()
    }

    fn set_updated(store: &MemoryStore, id: &str, secs: i64) {
        let mut map = store.write();
        if let Some(m) = map.get_mut(id) {
            m.updated = DateTime::from_timestamp(secs, 0).unwrap();
        }
    }

    #[test]
    fn prompt_block_ordering_and_format() {
        let (_d, store) = open();
        put(&store, "Old fact", MemoryKind::Fact, "f1", false);
        put(&store, "New project", MemoryKind::Project, "p1", false);
        put(&store, "Name", MemoryKind::Profile, "Minh", false);
        put(&store, "Units", MemoryKind::Preference, "metric", false);
        put(&store, "Pinned episode", MemoryKind::Episode, "e1", true);
        set_updated(&store, "old-fact", 100);
        set_updated(&store, "new-project", 900);
        set_updated(&store, "name", 300);
        set_updated(&store, "units", 400);
        set_updated(&store, "pinned-episode", 50);
        let block = store.prompt_block(10_000);
        let ids: Vec<&str> = block
            .lines()
            .map(|l| l.split(']').next().unwrap().trim_start_matches("- ["))
            .collect();
        assert_eq!(
            ids,
            ["pinned-episode", "units", "name", "new-project", "old-fact"]
        );
        assert!(block.starts_with("- [pinned-episode] Pinned episode: e1\n"));
        assert!(!block.contains("not shown"));
        assert_eq!(block, store.prompt_block(10_000)); // deterministic
    }

    #[test]
    fn prompt_block_budget_and_omitted_line() {
        let (_d, store) = open();
        for i in 0..5 {
            put(
                &store,
                &format!("Fact number {i}"),
                MemoryKind::Fact,
                "short",
                false,
            );
        }
        let one_line = "- [fact-number-0] Fact number 0: short".chars().count() + 1;
        let block = store.prompt_block(one_line * 2 + 3);
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[2].starts_with("(3 more memories not shown"));
        assert!(lines[2].contains("recall"));
        let none = store.prompt_block(5);
        assert_eq!(none.lines().count(), 1);
        assert!(none.starts_with("(5 more memories"));
        assert_eq!(
            MemoryStore::open(&_d.path().join("empty"))
                .unwrap()
                .prompt_block(100),
            ""
        );
    }

    #[test]
    fn prompt_block_truncates_long_content() {
        let (_d, store) = open();
        put(
            &store,
            "Long",
            MemoryKind::Fact,
            &format!("{}\nsecond line", "word ".repeat(100)),
            false,
        );
        let block = store.prompt_block(10_000);
        assert!(block.ends_with('…'));
        assert!(!block.contains('\n'));
        assert!(block.chars().count() < 260);
    }

    #[test]
    fn search_and_relevant_block_exclude_ids() {
        let (_d, store) = open();
        put(
            &store,
            "Hiking trips",
            MemoryKind::Fact,
            "Loves hiking in Da Lat",
            false,
        );
        put(
            &store,
            "Javis project",
            MemoryKind::Project,
            "Voice assistant; hiking the backlog",
            false,
        );
        put(&store, "Units", MemoryKind::Preference, "metric", false);
        let hits = store.search("hiking", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0.id, "hiking-trips");
        assert!(hits.iter().all(|(_, s)| *s > 0.0));

        let mut exclude = HashSet::new();
        let all = store.relevant_block("hiking", &exclude, 5);
        assert_eq!(all.lines().count(), 2);
        exclude.insert("hiking-trips".to_string());
        let filtered = store.relevant_block("hiking", &exclude, 5);
        assert_eq!(
            filtered,
            "- [javis-project] Javis project: Voice assistant; hiking the backlog"
        );
        assert_eq!(store.relevant_block("hiking", &exclude, 0), "");
        assert_eq!(store.relevant_block("zzzz", &HashSet::new(), 5), "");
        assert_eq!(
            store
                .relevant_block("hiking", &HashSet::new(), 1)
                .lines()
                .count(),
            1
        );
    }
}
