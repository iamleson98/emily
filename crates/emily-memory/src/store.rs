//! The memory store: one markdown file per memory (the source of truth), mirrored in RAM for
//! cheap reads and in a derived SQLite index ([`crate::index`]) for FTS5 and vectors.
//!
//! Every write goes to the markdown file atomically (temp file in the same directory, then
//! rename) before the map and the index are updated. The index is only a cache: if it is
//! missing, corrupt or out of date it is rebuilt from the files, and a failing index never
//! fails a write.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{
    LazyLock, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Utc};
use regex::Regex;

use crate::embed::Embedder;
use crate::error::MemoryError;
use crate::frontmatter::{memory_from_markdown, memory_to_markdown};
use crate::index::{FileStamp, Index, Row};
use crate::model::{Lifecycle, Memory, MemoryDraft, MemoryKind};
use crate::text::{content_hash, passage_text};

/// Longest slug id, in characters.
const MAX_SLUG_LEN: usize = 60;
/// Memory content is truncated to about this many characters in prompt blocks.
const PROMPT_CONTENT_CHARS: usize = 200;
/// The always-on (profile) part of the prompt never grows beyond this many characters, however
/// large `prompt_budget_chars` is: everything else is retrieved on demand.
pub const PROFILE_BUDGET_CHARS: usize = 2500;
/// File name of the derived index inside the memory directory.
pub const INDEX_FILE: &str = ".emily-index.sqlite";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// In-RAM copy of the embeddings for the active embedder, loaded on first semantic query.
#[derive(Default)]
pub(crate) struct VectorCache {
    pub(crate) model: String,
    pub(crate) items: Option<Vec<(String, Vec<f32>)>>,
}

/// What [`MemoryStore::upsert_outcome`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A new memory was created.
    Created,
    /// An existing memory was updated in place (same id, same title or a near-duplicate that
    /// was merged into it).
    Updated,
    /// The draft replaced a near-duplicate whose content differed: the old memory was kept but
    /// marked superseded.
    Superseded,
}

/// Thread-safe memory store. See the module docs.
pub struct MemoryStore {
    pub(crate) dir: PathBuf,
    pub(crate) inner: RwLock<BTreeMap<String, Memory>>,
    pub(crate) index: Mutex<Option<Index>>,
    pub(crate) embedder: RwLock<Option<std::sync::Arc<dyn Embedder>>>,
    pub(crate) vectors: RwLock<VectorCache>,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryStore")
            .field("dir", &self.dir)
            .field("memories", &self.read().len())
            .finish_non_exhaustive()
    }
}

/// One `*.md` file found while scanning the directory.
struct FileEntry {
    id: String,
    path: PathBuf,
    mtime_ns: i64,
    size: i64,
    mtime: DateTime<Utc>,
}

fn scan_dir(dir: &Path) -> Result<Vec<FileEntry>, MemoryError> {
    let mut out = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| MemoryError::io(dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| MemoryError::io(dir, e))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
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
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().ok();
        let mtime_ns = modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        out.push(FileEntry {
            id,
            path,
            mtime_ns,
            size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
            mtime: modified.map_or_else(now, DateTime::<Utc>::from),
        });
    }
    Ok(out)
}

impl MemoryStore {
    /// Open (creating if needed) the store directory, reconcile the derived index with the
    /// markdown files (only new or changed files are re-read) and load the memories.
    /// Malformed files are logged and skipped; they are never overwritten or deleted. A broken
    /// index is rebuilt; if it cannot be used at all the store runs from the files alone.
    pub fn open(dir: &Path) -> Result<Self, MemoryError> {
        std::fs::create_dir_all(dir).map_err(|e| MemoryError::io(dir, e))?;
        // An index left under the assistant's old name is renamed, not rebuilt.
        for outcome in emily_core::legacy::migrate_index_files(dir) {
            if let Some(msg) = outcome.message() {
                tracing::info!("memory index: {msg}");
            }
        }
        let index = match Index::open(&dir.join(INDEX_FILE)) {
            Ok(i) => Some(i),
            Err(e) => {
                tracing::warn!(error = %e, "memory index unavailable; using files only");
                None
            }
        };
        let store = Self {
            dir: dir.to_path_buf(),
            inner: RwLock::new(BTreeMap::new()),
            index: Mutex::new(index),
            embedder: RwLock::new(None),
            vectors: RwLock::new(VectorCache::default()),
        };
        store.refresh()?;
        tracing::debug!(count = store.read().len(), dir = %dir.display(), "memory store opened");
        Ok(store)
    }

    /// Re-scan the directory and pick up files that were added, edited or deleted outside
    /// this process. Costs one `stat` per file; only changed files are read.
    pub fn refresh(&self) -> Result<(), MemoryError> {
        let mut map = self.write();
        let files = scan_dir(&self.dir)?;
        let mut guard = self.lock_index();
        let Some(ix) = guard.as_mut() else {
            drop(guard);
            *map = self.parse_all(&files);
            return Ok(());
        };
        match Self::reconcile(ix, &files, &mut map) {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "memory index reconcile failed; reading files directly");
                drop(guard);
                *map = self.parse_all(&files);
                Ok(())
            }
        }
    }

    fn parse_all(&self, files: &[FileEntry]) -> BTreeMap<String, Memory> {
        let mut map = BTreeMap::new();
        for f in files {
            if let Some((m, _)) = read_memory(f) {
                map.insert(m.id.clone(), m);
            }
        }
        map
    }

    fn reconcile(
        ix: &mut Index,
        files: &[FileEntry],
        map: &mut BTreeMap<String, Memory>,
    ) -> Result<(), MemoryError> {
        let stamps = ix.stamps()?;
        let mut changed: Vec<Memory> = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        let present: HashSet<&str> = files.iter().map(|f| f.id.as_str()).collect();
        ix.transaction(|ix| {
            for f in files {
                let known = stamps.get(&f.id);
                if known.is_some_and(|s| s.mtime_ns == f.mtime_ns && s.size == f.size) {
                    continue;
                }
                let Some((m, stamp)) = read_memory_stamped(f) else {
                    if known.is_some() {
                        ix.remove(&f.id)?;
                        removed.push(f.id.clone());
                    }
                    continue;
                };
                if known.is_some_and(|s| s.file_hash == stamp.file_hash) {
                    ix.set_stamp(&f.id, &stamp)?; // touched but not edited
                    continue;
                }
                ix.put(&Row {
                    emb_hash: content_hash(&passage_text(&m.title, &m.content)),
                    memory: m.clone(),
                    stamp,
                })?;
                changed.push(m);
            }
            for id in stamps.keys().filter(|id| !present.contains(id.as_str())) {
                ix.remove(id)?;
                removed.push(id.clone());
            }
            Ok(())
        })?;
        if map.is_empty() {
            for m in ix.load_all()? {
                map.insert(m.id.clone(), m);
            }
        } else {
            for id in &removed {
                map.remove(id);
            }
            for m in changed.iter().cloned() {
                map.insert(m.id.clone(), m);
            }
        }
        if !changed.is_empty() || !removed.is_empty() {
            ix.gc_vectors(None)?;
        }
        Ok(())
    }

    pub(crate) fn read(&self) -> RwLockReadGuard<'_, BTreeMap<String, Memory>> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn write(&self) -> RwLockWriteGuard<'_, BTreeMap<String, Memory>> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn lock_index(&self) -> MutexGuard<'_, Option<Index>> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run `f` against the index if there is one; failures are logged (the index is a cache).
    pub(crate) fn with_index<T>(
        &self,
        f: impl FnOnce(&mut Index) -> Result<T, MemoryError>,
    ) -> Option<T> {
        let mut guard = self.lock_index();
        let ix = guard.as_mut()?;
        match f(ix) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(error = %e, "memory index update failed");
                None
            }
        }
    }

    /// Active memories (not superseded, retired or expired), most recently updated first.
    pub fn all(&self) -> Vec<Memory> {
        let at = now();
        let mut v: Vec<Memory> = self
            .read()
            .values()
            .filter(|m| m.is_active(at))
            .cloned()
            .collect();
        sort_newest(&mut v);
        v
    }

    /// Every memory including superseded, retired and expired ones, newest first.
    pub fn all_including_inactive(&self) -> Vec<Memory> {
        let mut v: Vec<Memory> = self.read().values().cloned().collect();
        sort_newest(&mut v);
        v
    }

    /// Look up one memory by id (any state).
    pub fn get(&self, id: &str) -> Option<Memory> {
        self.read().get(id).cloned()
    }

    /// Find an active memory whose title equals `title` after normalization.
    pub fn find_by_title(&self, title: &str) -> Option<Memory> {
        let key = normalize_title(title);
        if key.is_empty() {
            return None;
        }
        let at = now();
        self.read()
            .values()
            .find(|m| m.is_active(at) && normalize_title(&m.title) == key)
            .cloned()
    }

    /// Create or update a memory; see [`upsert_outcome`](Self::upsert_outcome).
    pub fn upsert(&self, draft: MemoryDraft) -> Result<Memory, MemoryError> {
        self.upsert_outcome(draft).map(|(m, _)| m)
    }

    /// Create or update a memory and say what happened.
    ///
    /// With `id: Some(..)` that memory is updated in place. With `id: None`:
    /// 1. an active memory with the same normalized title is updated in place (staying pinned
    ///    if it was);
    /// 2. otherwise, a near-duplicate (see [`find_near_duplicate`](Self::find_near_duplicate))
    ///    is merged into: in place when one text contains the other, else the old memory is
    ///    superseded by the new one;
    /// 3. otherwise a new memory is created (slug id from the title, made unique).
    ///
    /// Titles and content are trimmed; empty values and secret-looking text are rejected.
    pub fn upsert_outcome(&self, draft: MemoryDraft) -> Result<(Memory, Outcome), MemoryError> {
        let (title, content) = validate_draft(&draft)?;
        let dup = if draft.id.is_none()
            && self.find_by_title(&title).is_none()
            && draft.kind != MemoryKind::Episode
        {
            self.find_near_duplicate(&title, &content)
        } else {
            None
        };
        let result = {
            let mut map = self.write();
            let existing = match &draft.id {
                Some(id) => match map.get(id) {
                    Some(m) => Some(m.clone()),
                    None => return Err(MemoryError::NotFound(id.clone())),
                },
                None if draft.kind == MemoryKind::Episode => None,
                None => {
                    let key = normalize_title(&title);
                    let at = now();
                    (!key.is_empty())
                        .then(|| {
                            map.values()
                                .find(|m| m.is_active(at) && normalize_title(&m.title) == key)
                                .cloned()
                        })
                        .flatten()
                }
            };
            let at = now();
            match (existing, dup) {
                (Some(old), _) => {
                    let pinned = if draft.id.is_some() {
                        draft.pinned
                    } else {
                        draft.pinned || old.pinned
                    };
                    let memory = Memory {
                        id: old.id,
                        title,
                        kind: draft.kind,
                        content,
                        pinned,
                        created: old.created,
                        updated: at,
                        life: Lifecycle {
                            retired: None,
                            ..old.life
                        },
                    };
                    self.persist(&memory)?;
                    map.insert(memory.id.clone(), memory.clone());
                    (memory, Outcome::Updated)
                }
                (None, Some((old, _))) if contains_either(&old.content, &content) => {
                    let memory = Memory {
                        content: crate::text::merge_content(&old.content, &content),
                        pinned: old.pinned || draft.pinned,
                        updated: at,
                        life: Lifecycle {
                            retired: None,
                            ..old.life.clone()
                        },
                        ..old
                    };
                    self.persist(&memory)?;
                    map.insert(memory.id.clone(), memory.clone());
                    (memory, Outcome::Updated)
                }
                (None, Some((old, _))) => {
                    let new = self.supersede_locked(&mut map, old, &title, &content, &draft)?;
                    (new, Outcome::Superseded)
                }
                (None, None) => {
                    let memory = Memory {
                        id: unique_slug(&title, &map),
                        title,
                        kind: draft.kind,
                        content,
                        pinned: draft.pinned,
                        created: at,
                        updated: at,
                        life: Lifecycle::default(),
                    };
                    self.persist(&memory)?;
                    map.insert(memory.id.clone(), memory.clone());
                    (memory, Outcome::Created)
                }
            }
        };
        self.ensure_vector(&result.0);
        Ok(result)
    }

    /// Replace `old_id` with a new memory built from `draft`: the old file is kept, marked
    /// `superseded_by` the new one (and unpinned), and is excluded from retrieval. The new
    /// memory inherits the pin. Use when a fact changed ("moved to Da Nang"), not for refinements.
    pub fn supersede(&self, old_id: &str, draft: MemoryDraft) -> Result<Memory, MemoryError> {
        let (title, content) = validate_draft(&draft)?;
        let new = {
            let mut map = self.write();
            let old = map
                .get(old_id)
                .cloned()
                .ok_or_else(|| MemoryError::NotFound(old_id.to_string()))?;
            self.supersede_locked(&mut map, old, &title, &content, &draft)?
        };
        self.ensure_vector(&new);
        Ok(new)
    }

    fn supersede_locked(
        &self,
        map: &mut BTreeMap<String, Memory>,
        old: Memory,
        title: &str,
        content: &str,
        draft: &MemoryDraft,
    ) -> Result<Memory, MemoryError> {
        let at = now();
        let new = Memory {
            id: unique_slug(title, map),
            title: title.to_string(),
            kind: draft.kind,
            content: content.to_string(),
            pinned: draft.pinned || old.pinned,
            created: at,
            updated: at,
            life: Lifecycle::default(),
        };
        self.persist(&new)?;
        let retired_old = Memory {
            pinned: false,
            updated: at,
            life: Lifecycle {
                superseded_by: Some(new.id.clone()),
                ..old.life.clone()
            },
            ..old
        };
        self.persist(&retired_old)?;
        map.insert(new.id.clone(), new.clone());
        map.insert(retired_old.id.clone(), retired_old);
        Ok(new)
    }

    /// Change only the lifecycle of a memory (retire, mark superseded, expire) without
    /// touching `updated`. Returns the new state, or `None` if the id is unknown.
    pub fn update_life(
        &self,
        id: &str,
        f: impl FnOnce(&mut Lifecycle),
    ) -> Result<Option<Memory>, MemoryError> {
        let mut map = self.write();
        let Some(m) = map.get_mut(id) else {
            return Ok(None);
        };
        let mut next = m.clone();
        f(&mut next.life);
        self.persist(&next)?;
        *m = next.clone();
        Ok(Some(next))
    }

    /// Record that recall surfaced these memories: bumps `use_count` and `last_used`. The
    /// index and RAM are always updated; the markdown file is rewritten at most once per day
    /// per memory, so heavy use does not churn the user's files.
    pub fn touch(&self, ids: &[String]) {
        let at = now();
        let mut map = self.write();
        for id in ids {
            let Some(m) = map.get_mut(id) else { continue };
            let new_day = m
                .life
                .last_used
                .is_none_or(|t| t.date_naive() != at.date_naive());
            let mut next = m.clone();
            next.life.last_used = Some(at);
            next.life.use_count = next.life.use_count.saturating_add(1);
            if new_day {
                if let Err(e) = self.persist(&next) {
                    tracing::warn!(error = %e, id = %id, "could not record memory use");
                    continue;
                }
            } else {
                let (lu, uc) = (at, next.life.use_count);
                self.with_index(|ix| ix.set_usage(id, lu, uc));
            }
            *m = next;
        }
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
        self.with_index(|ix| ix.remove(id));
        Ok(true)
    }

    /// A compact, deterministic block for the system prompt: only the always-on tier, i.e.
    /// active pinned, profile and preference memories (pinned first, then profile, then
    /// preference; newest first within each), as `- [id] title: content` lines (content cut to
    /// about 200 characters). Lines are added until `min(budget_chars, PROFILE_BUDGET_CHARS)`
    /// would be exceeded; a final line says how many other active memories are retrievable
    /// with the `recall` tool. Empty string when there are no active memories.
    ///
    /// Also re-scans the memory folder, so edits made by hand since the last session are used.
    pub fn prompt_block(&self, budget_chars: usize) -> String {
        if let Err(e) = self.refresh() {
            tracing::warn!(error = %e, "memory refresh failed");
        }
        let budget = budget_chars.min(PROFILE_BUDGET_CHARS);
        let all = self.all(); // newest first; the sort below is stable
        let mut always: Vec<&Memory> = all
            .iter()
            .filter(|m| m.pinned || matches!(m.kind, MemoryKind::Profile | MemoryKind::Preference))
            .collect();
        always.sort_by_key(|m| match (m.pinned, m.kind) {
            (true, _) => 0,
            (false, MemoryKind::Profile) => 1,
            _ => 2,
        });
        let mut out = String::new();
        let mut used = 0usize;
        let mut shown = 0usize;
        for m in &always {
            let line = format_line(m);
            let cost = line.chars().count() + 1;
            if used + cost > budget {
                break;
            }
            out.push_str(&line);
            out.push('\n');
            used += cost;
            shown += 1;
        }
        let omitted = all.len() - shown;
        if omitted > 0 {
            let noun = if omitted == 1 { "memory" } else { "memories" };
            out.push_str(&format!(
                "({omitted} more {noun} not shown; use the recall tool to search them)\n"
            ));
        }
        out.trim_end().to_string()
    }

    /// Up to `limit` memories relevant to `query` whose ids are not in `prompt_block_ids`,
    /// formatted like [`prompt_block`](Self::prompt_block); records them as used. Empty string
    /// if none match.
    pub fn relevant_block(
        &self,
        query: &str,
        prompt_block_ids: &HashSet<String>,
        limit: usize,
    ) -> String {
        self.relevant_block_ids(query, prompt_block_ids, limit).0
    }

    /// Like [`relevant_block`](Self::relevant_block), but also returns the ids of the memories
    /// in the block, so the caller can leave them out of the next one.
    pub fn relevant_block_ids(
        &self,
        query: &str,
        exclude_ids: &HashSet<String>,
        limit: usize,
    ) -> (String, Vec<String>) {
        if limit == 0 {
            return (String::new(), Vec::new());
        }
        let opts = crate::retrieval::RecallOptions {
            limit: limit + exclude_ids.len(),
            ..Default::default()
        };
        let hits: Vec<Memory> = self
            .recall(query, &opts)
            .into_iter()
            .map(|h| h.memory)
            .filter(|m| !exclude_ids.contains(&m.id))
            .take(limit)
            .collect();
        let ids: Vec<String> = hits.iter().map(|m| m.id.clone()).collect();
        self.touch(&ids);
        let block = hits.iter().map(format_line).collect::<Vec<_>>().join("\n");
        (block, ids)
    }

    /// When the weekly tidy last ran (kept in the index), if ever.
    pub fn last_tidy(&self) -> Option<DateTime<Utc>> {
        let v = self.with_index(|ix| ix.meta("last_tidy")).flatten()?;
        DateTime::parse_from_rfc3339(&v)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }

    /// Whether a tidy is due at `at` (never ran, or last ran at least `every_days` ago).
    /// `false` when there is no index to record it in.
    pub fn tidy_due(&self, at: DateTime<Utc>, every_days: i64) -> bool {
        if self.lock_index().is_none() {
            return false;
        }
        self.last_tidy()
            .is_none_or(|t| at - t >= chrono::Duration::days(every_days))
    }

    /// Atomically claim the right to tidy: returns true (and records `at`) only if
    /// [`tidy_due`](Self::tidy_due), so two conversation ends never tidy at once.
    pub fn claim_tidy(&self, at: DateTime<Utc>, every_days: i64) -> bool {
        let mut guard = self.lock_index();
        let Some(ix) = guard.as_mut() else {
            return false;
        };
        let last = ix
            .meta("last_tidy")
            .ok()
            .flatten()
            .and_then(|v| DateTime::parse_from_rfc3339(&v).ok())
            .map(|t| t.with_timezone(&Utc));
        if last.is_some_and(|t| at - t < chrono::Duration::days(every_days)) {
            return false;
        }
        ix.set_meta("last_tidy", &at.to_rfc3339()).is_ok()
    }

    pub(crate) fn file_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.md"))
    }

    /// Write the memory file atomically and refresh its index row.
    pub(crate) fn persist(&self, m: &Memory) -> Result<(), MemoryError> {
        let text = memory_to_markdown(m);
        let target = self.write_file(&m.id, &text)?;
        let stamp = std::fs::metadata(&target).ok().map(|meta| FileStamp {
            mtime_ns: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
            file_hash: content_hash(&text),
        });
        if let Some(stamp) = stamp {
            let row = Row {
                emb_hash: content_hash(&passage_text(&m.title, &m.content)),
                memory: m.clone(),
                stamp,
            };
            self.with_index(|ix| ix.transaction(|ix| ix.put(&row)));
        }
        Ok(())
    }

    /// Atomically write a memory file: temp file in the same directory, then rename.
    fn write_file(&self, id: &str, text: &str) -> Result<PathBuf, MemoryError> {
        let target = self.file_path(id);
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .dir
            .join(format!(".{}.{}-{}.tmp", id, std::process::id(), n));
        let result = (|| {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &target)
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(MemoryError::io(&target, e));
        }
        Ok(target)
    }
}

fn read_memory(f: &FileEntry) -> Option<(Memory, String)> {
    let text = match std::fs::read_to_string(&f.path) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(path = %f.path.display(), error = %e, "skipping unreadable memory file");
            return None;
        }
    };
    match memory_from_markdown(&f.id, &text, f.mtime) {
        Ok(m) => Some((m, text)),
        Err(e) => {
            tracing::warn!(path = %f.path.display(), error = %e, "skipping malformed memory file");
            None
        }
    }
}

fn read_memory_stamped(f: &FileEntry) -> Option<(Memory, FileStamp)> {
    let (m, text) = read_memory(f)?;
    let stamp = FileStamp {
        mtime_ns: f.mtime_ns,
        size: f.size,
        file_hash: content_hash(&text),
    };
    Some((m, stamp))
}

fn sort_newest(v: &mut [Memory]) {
    v.sort_by(|a, b| {
        b.updated
            .cmp(&a.updated)
            .then(b.created.cmp(&a.created))
            .then(a.id.cmp(&b.id))
    });
}

fn validate_draft(draft: &MemoryDraft) -> Result<(String, String), MemoryError> {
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
    Ok((title, content))
}

/// True when one text (case-insensitively) contains the other.
fn contains_either(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().to_lowercase(), b.trim().to_lowercase());
    a.contains(&b) || b.contains(&a)
}

pub(crate) fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap_or_else(Utc::now)
}

pub(crate) fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Title key for deduplication: lowercase alphanumerics only, so case, whitespace and
/// punctuation differences are ignored.
pub(crate) fn normalize_title(title: &str) -> String {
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

pub(crate) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// `- [id] title: content` with content flattened to one line and truncated.
pub(crate) fn format_line(m: &Memory) -> String {
    let content = truncate_chars(&collapse_whitespace(&m.content), PROMPT_CONTENT_CHARS);
    if m.kind == MemoryKind::Episode {
        format!(
            "- [{}] {} ({}): {}",
            m.id,
            m.title,
            m.created.format("%Y-%m-%d"),
            content
        )
    } else {
        format!("- [{}] {}: {}", m.id, m.title, content)
    }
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
                "Project Emily",
                MemoryKind::Project,
                "Voice assistant",
            ))
            .unwrap();
        let mut d = draft(
            "Project Emily",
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
    fn prompt_block_holds_only_the_always_on_tier() {
        let (_d, store) = open();
        put(&store, "Old fact", MemoryKind::Fact, "f1", false);
        put(&store, "New project", MemoryKind::Project, "p1", false);
        put(&store, "Name", MemoryKind::Profile, "Minh", false);
        put(&store, "Units", MemoryKind::Preference, "metric", false);
        put(&store, "Pinned episode", MemoryKind::Episode, "e1", true);
        set_updated(&store, "name", 300);
        set_updated(&store, "units", 400);
        let block = store.prompt_block(10_000);
        let lines: Vec<&str> = block.lines().collect();
        let ids: Vec<&str> = lines[..3]
            .iter()
            .map(|l| l.split(']').next().unwrap().trim_start_matches("- ["))
            .collect();
        assert_eq!(ids, ["pinned-episode", "name", "units"]);
        assert!(block.starts_with("- [pinned-episode] Pinned episode (")); // episodes show a date
        assert_eq!(lines.len(), 4);
        assert!(lines[3].starts_with("(2 more memories not shown"));
        assert_eq!(block, store.prompt_block(10_000)); // deterministic
    }

    #[test]
    fn prompt_block_budget_and_omitted_line() {
        let (_d, store) = open();
        for i in 0..5 {
            put(
                &store,
                &format!("Setting number {i}"),
                MemoryKind::Preference,
                &format!("short {}", ["alpha", "bravo", "carrot", "delta", "echo"][i]),
                false,
            );
        }
        let one_line = "- [setting-number-0] Setting number 0: short alpha"
            .chars()
            .count()
            + 1;
        let block = store.prompt_block(one_line * 2 + 3);
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[2].starts_with("(3 more memories not shown"),
            "{block}"
        );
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
    fn inactive_memories_stay_out_of_prompts_and_search() {
        let (_d, store) = open();
        put(
            &store,
            "Lives in Hanoi",
            MemoryKind::Profile,
            "Lives in Hanoi.",
            false,
        );
        let new = store
            .supersede(
                "lives-in-hanoi",
                MemoryDraft {
                    id: None,
                    title: "Lives in Da Nang".into(),
                    kind: MemoryKind::Profile,
                    content: "Lives in Da Nang.".into(),
                    pinned: false,
                },
            )
            .unwrap();
        let old = store.get("lives-in-hanoi").unwrap();
        assert_eq!(old.life.superseded_by.as_deref(), Some(new.id.as_str()));
        assert_eq!(old.content, "Lives in Hanoi."); // history is kept
        assert!(store.prompt_block(1000).contains("Da Nang"));
        assert!(!store.prompt_block(1000).contains("Hanoi"));
        assert!(store.search("Hanoi", 5).is_empty());
        assert_eq!(store.all().len(), 1);
        assert_eq!(store.all_including_inactive().len(), 2);
        let again = MemoryStore::open(&_d.path().join("memory")).unwrap();
        assert!(
            again
                .get("lives-in-hanoi")
                .unwrap()
                .life
                .superseded_by
                .is_some()
        );
        put(
            &store,
            "In Tokyo",
            MemoryKind::Fact,
            "Trip to Tokyo.",
            false,
        );
        store
            .update_life("in-tokyo", |l| {
                l.valid_until = Some(Utc::now() - chrono::Duration::days(1))
            })
            .unwrap();
        assert!(store.search("Tokyo", 5).is_empty());
    }

    #[test]
    fn prompt_block_truncates_long_content() {
        let (_d, store) = open();
        put(
            &store,
            "Long",
            MemoryKind::Preference,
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
            "Emily project",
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
            "- [emily-project] Emily project: Voice assistant; hiking the backlog"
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

    #[test]
    fn relevant_block_ids_reports_what_it_showed_so_the_next_call_can_skip_it() {
        let (_d, store) = open();
        put(
            &store,
            "Hiking trips",
            MemoryKind::Fact,
            "Loves hiking",
            false,
        );
        put(
            &store,
            "Emily project",
            MemoryKind::Project,
            "Voice assistant; hiking the backlog",
            false,
        );
        let mut shown = HashSet::new();
        let (block, ids) = store.relevant_block_ids("hiking", &shown, 1);
        assert_eq!(block.lines().count(), 1);
        assert_eq!(ids.len(), 1);
        shown.extend(ids.clone());
        let (_, more) = store.relevant_block_ids("hiking", &shown, 1);
        assert_eq!(more.len(), 1);
        assert_ne!(more, ids, "the other memory comes next");
        shown.extend(more);
        let (block, ids) = store.relevant_block_ids("hiking", &shown, 1);
        assert!(block.is_empty());
        assert!(ids.is_empty());
    }

    #[test]
    fn near_duplicate_is_merged_not_added() {
        let (_d, store) = open();
        let first = put(
            &store,
            "Prefers English replies",
            MemoryKind::Preference,
            "Wants replies in English.",
            false,
        );
        let (second, outcome) = store
            .upsert_outcome(draft(
                "Prefers replies in English",
                MemoryKind::Preference,
                "Wants replies in English.",
            ))
            .unwrap();
        assert_eq!(
            (second.id.as_str(), outcome),
            (first.id.as_str(), Outcome::Updated)
        );
        assert_eq!(store.all().len(), 1);
        let (third, outcome) = store
            .upsert_outcome(draft(
                "Prefers replies in French",
                MemoryKind::Preference,
                "Wants replies in French.",
            ))
            .unwrap();
        assert_eq!(outcome, Outcome::Superseded);
        assert_eq!(store.all().len(), 1);
        assert_eq!(store.all()[0].id, third.id);
        put(
            &store,
            "Likes coffee",
            MemoryKind::Fact,
            "Flat white.",
            false,
        );
        put(&store, "Likes tea", MemoryKind::Fact, "Green tea.", false);
        assert_eq!(store.all().len(), 3);
        let e1 = put(
            &store,
            "Chat about trip",
            MemoryKind::Episode,
            "Planned a trip.",
            false,
        );
        let e2 = put(
            &store,
            "Chat about trip",
            MemoryKind::Episode,
            "Planned a trip.",
            false,
        );
        assert_ne!(e1.id, e2.id);
    }

    #[test]
    fn external_edits_and_deleted_index_are_handled() {
        let dir = TempDir::new();
        let mdir = dir.path().join("memory");
        let store = MemoryStore::open(&mdir).unwrap();
        put(
            &store,
            "Likes pho",
            MemoryKind::Fact,
            "Especially from the corner stall.",
            false,
        );
        put(
            &store,
            "Owns a bicycle",
            MemoryKind::Fact,
            "Red commuter bike.",
            false,
        );
        drop(store);
        std::fs::write(
            mdir.join("likes-pho.md"),
            "---\ntitle: Likes pho\n---\nNow prefers banh mi instead.\n",
        )
        .unwrap();
        std::fs::write(
            mdir.join("new.md"),
            "---\ntitle: Brand new\n---\nZebra facts.\n",
        )
        .unwrap();
        std::fs::remove_file(mdir.join("owns-a-bicycle.md")).unwrap();
        let reopened = MemoryStore::open(&mdir).unwrap();
        assert!(
            reopened
                .search("banh", 3)
                .iter()
                .any(|(m, _)| m.id == "likes-pho")
        );
        assert!(reopened.search("corner stall", 3).is_empty());
        assert_eq!(reopened.search("zebra", 3)[0].0.id, "new");
        assert!(reopened.get("owns-a-bicycle").is_none());
        std::fs::write(
            mdir.join("new.md"),
            "---\ntitle: Brand new\n---\nGiraffe facts, longer now.\n",
        )
        .unwrap();
        reopened.refresh().unwrap();
        assert!(reopened.search("zebra", 3).is_empty());
        assert_eq!(reopened.search("giraffe", 3).len(), 1);
        drop(reopened);
        std::fs::remove_file(mdir.join(INDEX_FILE)).unwrap();
        let rebuilt = MemoryStore::open(&mdir).unwrap();
        assert_eq!(rebuilt.all().len(), 2);
        assert_eq!(rebuilt.search("giraffe", 3).len(), 1);
        drop(rebuilt);
        std::fs::write(mdir.join(INDEX_FILE), b"this is not sqlite at all").unwrap();
        let healed = MemoryStore::open(&mdir).unwrap();
        assert_eq!(healed.search("giraffe", 3).len(), 1);
    }

    #[test]
    fn stemming_matches_inflections() {
        let (_d, store) = open();
        put(
            &store,
            "Runs marathons",
            MemoryKind::Fact,
            "Trains for a marathon each spring.",
            false,
        );
        assert_eq!(
            store.search("running marathon", 3)[0].0.id,
            "runs-marathons"
        );
        assert_eq!(store.search("trains", 3).len(), 1);
    }

    #[test]
    fn touch_updates_usage_and_writes_the_file_once_a_day() {
        let (_d, store) = open();
        let m = put(&store, "Likes pho", MemoryKind::Fact, "Pho.", false);
        store.touch(std::slice::from_ref(&m.id));
        store.touch(std::slice::from_ref(&m.id));
        let now = store.get(&m.id).unwrap();
        assert_eq!(now.life.use_count, 2);
        assert!(now.life.last_used.is_some());
        let on_disk = std::fs::read_to_string(store.file_path(&m.id)).unwrap();
        assert!(on_disk.contains("use_count: 1"), "{on_disk}");
        assert_eq!(now.updated, m.updated);
    }

    #[test]
    fn works_without_an_index() {
        let (_d, store) = open();
        put(&store, "Likes pho", MemoryKind::Fact, "Pho.", false);
        *store.lock_index() = None;
        assert!(store.search("pho", 3).is_empty());
        assert_eq!(store.all().len(), 1);
        put(&store, "Likes tea", MemoryKind::Fact, "Tea.", false);
        store.refresh().unwrap();
        assert_eq!(store.all().len(), 2);
    }

    #[test]
    #[ignore = "timing probe: cargo test --release -p emily-memory -- --ignored --nocapture"]
    fn startup_time_with_5000_memories() {
        let dir = TempDir::new();
        let mdir = dir.path().join("memory");
        std::fs::create_dir_all(&mdir).unwrap();
        let words = [
            "garden", "coffee", "project", "sister", "travel", "rust", "guitar", "pho", "kayak",
            "invoice",
        ];
        for i in 0..5000 {
            let body = format!(
                "The user has note number {i} about {} and {} with {} details.",
                words[i % 10],
                words[(i / 10) % 10],
                words[(i / 100) % 10]
            );
            std::fs::write(
                mdir.join(format!("note-{i}.md")),
                format!("---\ntitle: Note {i} {}\nkind: fact\ncreated: 2026-01-01T00:00:00Z\nupdated: 2026-01-01T00:00:00Z\n---\n{body}\n", words[i % 10]),
            )
            .unwrap();
        }
        let t = std::time::Instant::now();
        let cold = MemoryStore::open(&mdir).unwrap();
        println!("cold open (index build): {:?}", t.elapsed());
        drop(cold);
        let mut warm_times = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let s = MemoryStore::open(&mdir).unwrap();
            warm_times.push(t.elapsed());
            assert_eq!(s.all().len(), 5000);
        }
        println!("warm open x5: {warm_times:?}");
        let s = MemoryStore::open(&mdir).unwrap();
        let t = std::time::Instant::now();
        let hits = s.search("kayak invoice", 5);
        println!("one search: {:?} ({} hits)", t.elapsed(), hits.len());
    }
}
