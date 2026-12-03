//! `undo_change`: take back the last change(s) Emily made to files in this conversation.
//!
//! Every change made through the file tools (edit, write, move, delete, new folder) leaves a
//! small entry in an [`UndoJournal`]: the text of a file before it was changed is copied into a
//! private folder in Emily's data folder (owner only), moves and deletes are remembered by path.
//! The journal is small (a few dozen entries, a few megabytes) and is emptied when the
//! conversation ends.
//!
//! Rules:
//! - Undo goes backwards, newest change first.
//! - A file is only put back when it still holds exactly what Emily wrote. If somebody changed
//!   it since, the undo says so and does nothing.
//! - Inside the workspace an undo happens at once. Anywhere else it is a change like any other:
//!   it is staged and made after the user's yes (and goes through the same path checks).
//! - A deleted file is put back from the Trash (Windows: the Recycle Bin) when its place there
//!   is known. Otherwise the answer says it is in the Trash, and never that it was put back.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::file_ops::{EDIT_LOCK, FileOps, Mode, change_file, resolve_user_path};
use super::files::write_atomic;
use super::platform_paths::{put_back_name, trash_name};
use super::{Tool, ToolContext, opt_str_field};
use crate::confirm::PendingAction;
use crate::error::AgentError;

/// Entries kept; older ones are forgotten.
const MAX_ENTRIES: usize = 30;
/// Total size of the saved file texts.
const MAX_SNAPSHOT_BYTES: u64 = 16 * 1024 * 1024;
/// Largest file text saved for one entry.
const MAX_SNAPSHOT_FILE: usize = 2 * 1024 * 1024;
/// Changes undone by one call.
const MAX_COUNT: usize = 5;

fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

/// A hash of file content, to tell whether a file is still what Emily wrote.
pub(crate) fn content_hash(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Where a deleted file went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrashPlace {
    /// A real path to move it back from (macOS: its place in `~/.Trash`).
    // Elsewhere only the tests' fake bins make one (computer care, which does too, is macOS only).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Path(PathBuf),
    /// Windows and Linux: the id of its item in the bin (see [`super::recycle_bin`]).
    #[cfg(not(target_os = "macos"))]
    BinItem(std::ffi::OsString),
}

/// What changed, and what is needed to take it back.
#[derive(Debug, Clone)]
pub(crate) enum UndoKind {
    /// A file was written or edited. `before` is the saved earlier text; `None`: the file was
    /// new. `after_hash` identifies what Emily wrote.
    Content {
        before: Option<PathBuf>,
        after_hash: u64,
    },
    /// A file or folder was moved from `from` to the entry's path.
    Moved { from: PathBuf },
    /// The entry's path was moved to the Trash; `trashed` is where it went, when known.
    Trashed { trashed: Option<TrashPlace> },
    /// Folders were created (the entry's path is the deepest one); top first.
    Folders { created: Vec<PathBuf> },
}

/// One change.
#[derive(Debug, Clone)]
pub(crate) struct UndoEntry {
    pub id: u64,
    pub kind: UndoKind,
    /// The (canonical) path the change ended at.
    pub path: PathBuf,
    /// A speakable name of it ("src/main.rs", "~/Desktop/a.txt").
    pub label: String,
    /// "edit", "write" ...
    pub what: &'static str,
    snapshot_bytes: u64,
    /// Entries of one deed that is undone as a whole (an uninstall: the app and its leftovers).
    /// `None`: the entry stands alone.
    group: Option<u64>,
}

/// A file text saved before a change. Dropped without being recorded, it deletes its copy.
pub(crate) struct Prior {
    snapshot: Option<PathBuf>,
    size: u64,
    /// Whether the file existed (and so a missing copy means it could not be saved).
    existed: bool,
}

impl Drop for Prior {
    fn drop(&mut self) {
        if let Some(p) = self.snapshot.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The changes made in this conversation. Cheap to share (`Arc`).
pub(crate) struct UndoJournal {
    dir: PathBuf,
    entries: Mutex<Vec<UndoEntry>>,
    next: AtomicU64,
}

impl UndoJournal {
    /// A journal keeping its copies in `dir`. Leftovers of an earlier run are removed.
    pub(crate) fn new(dir: PathBuf) -> Self {
        let _ = std::fs::remove_dir_all(&dir);
        Self {
            dir,
            entries: Mutex::new(Vec::new()),
            next: AtomicU64::new(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<UndoEntry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ensure_dir(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    /// Save the text a file has now, before it is changed. `old` is `None` when there is no file.
    pub(crate) fn save_before(&self, old: Option<&[u8]>) -> Prior {
        let Some(bytes) = old else {
            return Prior {
                snapshot: None,
                size: 0,
                existed: false,
            };
        };
        let mut prior = Prior {
            snapshot: None,
            size: 0,
            existed: true,
        };
        if bytes.len() > MAX_SNAPSHOT_FILE || self.ensure_dir().is_err() {
            return prior;
        }
        let path = self.dir.join(format!(
            "{}.before",
            self.next.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let saved = opts.open(&path).and_then(|mut f| {
            use std::io::Write;
            f.write_all(bytes)
        });
        if saved.is_ok() {
            prior.snapshot = Some(path);
            prior.size = bytes.len() as u64;
        } else {
            let _ = std::fs::remove_file(&path);
        }
        prior
    }

    /// The text of `path` as it is now, for [`save_before`](Self::save_before) (`None`: no such
    /// regular file, or too large to save).
    pub(crate) fn read_current(path: &Path) -> Option<Vec<u8>> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_SNAPSHOT_FILE as u64 {
            return None;
        }
        std::fs::read(path).ok()
    }

    fn push(&self, mut entry: UndoEntry) {
        entry.id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.lock();
        entries.push(entry);
        let mut total: u64 = entries.iter().map(|e| e.snapshot_bytes).sum();
        while entries.len() > MAX_ENTRIES || total > MAX_SNAPSHOT_BYTES {
            let old = entries.remove(0);
            total -= old.snapshot_bytes;
            drop_snapshot(&old);
        }
    }

    /// Remember that `path` now holds `after` (a write or an edit). Nothing is recorded when the
    /// earlier text could not be saved.
    pub(crate) fn record_content(
        &self,
        mut prior: Prior,
        path: &Path,
        label: &str,
        what: &'static str,
        after: &[u8],
    ) {
        if prior.existed && prior.snapshot.is_none() {
            return;
        }
        self.push(UndoEntry {
            id: 0,
            kind: UndoKind::Content {
                before: prior.snapshot.take(),
                after_hash: content_hash(after),
            },
            path: path.to_path_buf(),
            label: label.to_owned(),
            what,
            snapshot_bytes: prior.size,
            group: None,
        });
    }

    pub(crate) fn record_move(&self, from: &Path, to: &Path, label: &str) {
        self.push(UndoEntry {
            id: 0,
            kind: UndoKind::Moved {
                from: from.to_path_buf(),
            },
            path: to.to_path_buf(),
            label: label.to_owned(),
            what: "move",
            snapshot_bytes: 0,
            group: None,
        });
    }

    pub(crate) fn record_trash(&self, path: &Path, trashed: Option<TrashPlace>, label: &str) {
        self.push(UndoEntry {
            id: 0,
            kind: UndoKind::Trashed { trashed },
            path: path.to_path_buf(),
            label: label.to_owned(),
            what: "delete",
            snapshot_bytes: 0,
            group: None,
        });
    }

    /// Like [`UndoJournal::record_trash`], for what computer care moved to the Trash (an app and
    /// its leftovers, Xcode archives). Their places (`/Applications`, `~/Library`) are off limits to the file tools, so
    /// the undo of such an entry is checked by [`UndoRun::check`] in its own way.
    // Computer care is macOS only until Batch 3 of the Windows plan.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn record_care_trash(
        &self,
        path: &Path,
        trashed: Option<TrashPlace>,
        label: &str,
        group: u64,
        what: &'static str,
    ) {
        self.push(UndoEntry {
            id: 0,
            kind: UndoKind::Trashed { trashed },
            path: path.to_path_buf(),
            label: label.to_owned(),
            what,
            snapshot_bytes: 0,
            group: Some(group),
        });
    }

    /// A number for entries that are undone together.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn new_group(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn record_folders(&self, created: Vec<PathBuf>, label: &str) {
        let Some(deepest) = created.last().cloned() else {
            return;
        };
        self.push(UndoEntry {
            id: 0,
            kind: UndoKind::Folders { created },
            path: deepest,
            label: label.to_owned(),
            what: "new folder",
            snapshot_bytes: 0,
            group: None,
        });
    }

    /// The newest `count` changes, newest first; only those that touch `path` when it is given.
    /// The entries of one deed (an uninstall) are one change: all of them come back, the first
    /// one made (the app) last.
    pub(crate) fn latest(&self, path: Option<&Path>, count: usize) -> Vec<UndoEntry> {
        let entries = self.lock();
        let key = |e: &UndoEntry| e.group.unwrap_or(e.id);
        let mut keys: Vec<u64> = Vec::new();
        for e in entries.iter().rev() {
            if keys.len() >= count {
                break;
            }
            if path.is_none_or(|p| e.touches(p)) && !keys.contains(&key(e)) {
                keys.push(key(e));
            }
        }
        entries
            .iter()
            .rev()
            .filter(|e| keys.contains(&key(e)))
            .cloned()
            .collect()
    }

    /// Forget one entry (done or given up).
    pub(crate) fn remove(&self, id: u64) {
        let mut entries = self.lock();
        if let Some(i) = entries.iter().position(|e| e.id == id) {
            let old = entries.remove(i);
            drop_snapshot(&old);
        }
    }

    /// Forget everything (the conversation ended).
    pub(crate) fn clear(&self) {
        let old: Vec<UndoEntry> = std::mem::take(&mut *self.lock());
        for e in &old {
            drop_snapshot(e);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

fn drop_snapshot(e: &UndoEntry) {
    if let UndoKind::Content {
        before: Some(p), ..
    } = &e.kind
    {
        let _ = std::fs::remove_file(p);
    }
}

impl UndoEntry {
    fn touches(&self, p: &Path) -> bool {
        self.path == p || matches!(&self.kind, UndoKind::Moved { from } if from == p)
    }

    /// The paths the undo will change, with how each is checked.
    fn plan(&self) -> Vec<(PathBuf, Mode)> {
        match &self.kind {
            UndoKind::Content {
                before: Some(_), ..
            } => vec![(self.path.clone(), Mode::Write)],
            UndoKind::Content { before: None, .. } => vec![(self.path.clone(), Mode::Existing)],
            UndoKind::Moved { from } => {
                vec![(self.path.clone(), Mode::Entry), (from.clone(), Mode::New)]
            }
            UndoKind::Trashed { .. } => vec![(self.path.clone(), Mode::New)],
            UndoKind::Folders { created } => created
                .iter()
                .map(|p| (p.clone(), Mode::Existing))
                .collect(),
        }
    }
}

/// Everything needed to make one undo, now or after a yes.
struct UndoRun {
    ops: FileOps,
    workspace: PathBuf,
    entry: UndoEntry,
}

impl UndoRun {
    /// Check every path again under the file rules; returns whether they are all in the
    /// workspace.
    fn check(&self) -> Result<bool, AgentError> {
        // Put back from the Trash into the place `uninstall_app` took it from: only that, and
        // only when nothing is there now.
        if self.entry.group.is_some() {
            if self.entry.path.symlink_metadata().is_ok() {
                return Err(err(
                    "something exists at the old place now, so I did not put it back",
                ));
            }
            return Ok(false);
        }
        let mut inside = true;
        for (path, mode) in self.entry.plan() {
            let r = resolve_user_path(
                &path.to_string_lossy(),
                &self.workspace,
                self.ops.env(),
                mode,
            )?;
            if r.full != path {
                return Err(err("the file's location changed since the change was made"));
            }
            inside &= r.in_workspace;
        }
        Ok(inside)
    }

    /// Make the undo. Returns the deed in the past tense, without a final full stop.
    async fn run(self) -> Result<String, AgentError> {
        let _guard = EDIT_LOCK.lock().await;
        let in_workspace = self.check()?;
        let env = std::sync::Arc::clone(self.ops.env());
        let journal = std::sync::Arc::clone(self.ops.journal());
        let entry = self.entry;
        // A file Emily created goes to the Trash, not into thin air: even an undo stays
        // reversible by hand.
        if matches!(entry.kind, UndoKind::Content { before: None, .. }) {
            let checked = entry.clone();
            tokio::task::spawn_blocking(move || verify_unchanged(&checked))
                .await
                .map_err(|e| err(format!("undo failed: {e}")))??;
            (self.ops.trash())(entry.path.clone()).await?;
            journal.remove(entry.id);
            return Ok(format!("removed {}, which I created", entry.label));
        }
        tokio::task::spawn_blocking(move || {
            let done = undo_blocking(&env, &entry, in_workspace)?;
            journal.remove(entry.id);
            Ok(done)
        })
        .await
        .map_err(|e| err(format!("undo failed: {e}")))?
    }
}

/// Fails unless the file of a `Content` entry is still there, as Emily left it.
fn verify_unchanged(entry: &UndoEntry) -> Result<(), AgentError> {
    let UndoKind::Content { after_hash, .. } = &entry.kind else {
        return Ok(());
    };
    let label = &entry.label;
    let now = std::fs::read(&entry.path).map_err(|_| {
        err(format!(
            "{label} is not there any more, so I cannot undo that"
        ))
    })?;
    if content_hash(&now) != *after_hash {
        return Err(err(format!(
            "{label} has changed since my {}, so I did not undo it",
            entry.what
        )));
    }
    Ok(())
}

fn undo_blocking(
    env: &super::file_ops::FileEnv,
    entry: &UndoEntry,
    in_workspace: bool,
) -> Result<String, AgentError> {
    let label = &entry.label;
    match &entry.kind {
        UndoKind::Content { before, after_hash } => {
            let now = std::fs::read(&entry.path).map_err(|_| {
                err(format!(
                    "{label} is not there any more, so I cannot undo that"
                ))
            })?;
            if content_hash(&now) != *after_hash {
                return Err(err(format!(
                    "{label} has changed since my {}, so I did not undo it",
                    entry.what
                )));
            }
            match before {
                Some(snapshot) => {
                    let old = std::fs::read(snapshot).map_err(|_| {
                        err("the saved earlier text is gone, so I cannot undo that")
                    })?;
                    if in_workspace {
                        let perms = std::fs::metadata(&entry.path).ok().map(|m| m.permissions());
                        write_atomic(&entry.path, &old)?;
                        if let Some(p) = perms {
                            let _ = std::fs::set_permissions(&entry.path, p);
                        }
                    } else {
                        change_file(env, &entry.path, &old)?;
                    }
                    Ok(format!("undid the {} of {label}", entry.what))
                }
                // Handled in `run`, through the Trash.
                None => Err(err("internal: a created file is undone through the Trash")),
            }
        }
        UndoKind::Moved { from } => {
            if entry.path.symlink_metadata().is_err() {
                return Err(err(format!("{label} is not there any more")));
            }
            if from.symlink_metadata().is_ok() {
                return Err(err(
                    "something exists at the old place now, so I did not move it back",
                ));
            }
            if let Some(parent) = from.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&entry.path, from)
                .map_err(|e| err(format!("could not move it back: {e}")))?;
            Ok(format!("moved {label} back to its old place"))
        }
        UndoKind::Trashed { trashed } => {
            let name = entry
                .path
                .file_name()
                .map_or_else(|| label.clone(), |n| n.to_string_lossy().into_owned());
            let bin = trash_name();
            let look = format!(
                "It should still be in the {bin}, named {name}: open the {bin} and choose {}",
                put_back_name()
            );
            match trashed {
                Some(TrashPlace::Path(t)) if t.symlink_metadata().is_ok() => {
                    if let Some(parent) = entry.path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::rename(t, &entry.path)
                        .map_err(|e| err(format!("could not put it back: {e}")))?;
                    // A launch agent is read when the user logs in.
                    let again = if entry
                        .path
                        .components()
                        .any(|c| c.as_os_str() == "LaunchAgents")
                    {
                        "; it starts again at next login"
                    } else {
                        ""
                    };
                    Ok(format!("put {label} back from the {bin}{again}"))
                }
                // It was there once and is gone: the Trash was emptied, or it was put back.
                Some(TrashPlace::Path(_)) => Ok(format!(
                    "I cannot put {label} back: it is no longer in the {bin} where I put it"
                )),
                #[cfg(not(target_os = "macos"))]
                Some(TrashPlace::BinItem(id)) => restore_from_bin(id, entry, &name),
                // Nothing more can be done by code: say where to look, and drop the entry.
                None if cfg!(target_os = "macos") => {
                    Ok(format!("I could not put {label} back myself. {look}"))
                }
                // Outside macOS: it was never confirmed in the bin.
                None => Ok(format!(
                    "I could not put {label} back myself: I could not confirm that it went to \
                     the {bin}. If it is there, open the {bin} and choose {} on {name}",
                    put_back_name()
                )),
            }
        }
        UndoKind::Folders { created } => {
            for dir in created.iter().rev() {
                match std::fs::remove_dir(dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        return Err(err(format!(
                            "the folder {label} is not empty, so I left it"
                        )));
                    }
                }
            }
            Ok(format!("removed the folder {label}, which I made"))
        }
    }
}

/// Puts the bin item `id` back at the entry's path (Windows, Linux). Says it was put back
/// only when the file is at its old place afterwards.
#[cfg(not(target_os = "macos"))]
fn restore_from_bin(
    id: &std::ffi::OsString,
    entry: &UndoEntry,
    name: &str,
) -> Result<String, AgentError> {
    use super::recycle_bin::{Restore, restore};
    let (label, bin) = (&entry.label, trash_name());
    let look = format!(
        "If it is still there, open the {bin} and choose {} on {name}",
        put_back_name()
    );
    match restore(id, &entry.path) {
        Ok(Restore::Done) if entry.path.symlink_metadata().is_ok() => {
            Ok(format!("put {label} back from the {bin}"))
        }
        Ok(Restore::Done) => Err(err(format!(
            "the {bin} did not put {label} back where it was. {look}"
        ))),
        Ok(Restore::NotInBin) => Ok(format!(
            "I cannot put {label} back: I did not find it in the {bin} any more. {look}"
        )),
        Ok(Restore::Occupied) => Err(err(
            "something exists at the old place now, so I did not put it back",
        )),
        Err(e) => Err(err(format!(
            "I could not put {label} back from the {bin} ({e}). {look}"
        ))),
    }
}

/// Takes back Emily's latest changes to files.
pub struct UndoChange(pub(crate) FileOps);

#[async_trait]
impl Tool for UndoChange {
    fn sensitive(&self) -> bool {
        true
    }

    fn reset_session(&self) {
        self.0.journal().clear();
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "undo_change".into(),
            description: "Undo the last change(s) Emily made to files in this conversation: an \
                          edit, a write, a move, a delete or a new folder. Newest first. A file \
                          is only put back if nobody changed it since. Inside the workspace it \
                          happens at once; elsewhere Emily asks the user first. Use it when the \
                          user says undo, revert, go back or that was wrong."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Only undo the latest change to this file or folder (default: the latest change of any file)."},
                    "count": {"type": "integer", "minimum": 1, "maximum": MAX_COUNT, "description": "How many changes to undo, newest first (default 1)."}
                },
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Undoing that.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let ops = &self.0;
        let count = input
            .get("count")
            .and_then(Value::as_u64)
            .map_or(1, |c| (c as usize).clamp(1, MAX_COUNT));
        let filter = match opt_str_field(&input, "path") {
            None => None,
            Some(p) => Some(
                ops.resolve(ctx, p, Mode::Write)
                    .or_else(|_| ops.resolve(ctx, p, Mode::Entry))?
                    .full,
            ),
        };
        let entries = ops.journal().latest(filter.as_deref(), count);
        if entries.is_empty() {
            return Ok("There is no change of mine to undo in this conversation.".into());
        }
        let runs: Vec<UndoRun> = entries
            .into_iter()
            .map(|entry| UndoRun {
                ops: ops.clone(),
                workspace: ctx.workspace.clone(),
                entry,
            })
            .collect();
        // Everything in the workspace happens now; if any step reaches beyond it, all of them
        // wait for the user's yes, in order.
        let mut all_inside = true;
        for run in &runs {
            all_inside &= run.check()?;
        }
        // Trust mode: reaching beyond the workspace needs no yes either (the originals are in
        // the journal and the Trash).
        let from_bin = format!("put it back from the {}", trash_name());
        if all_inside || ctx.trust() == super::trust::Trust::On {
            let mut done = Vec::new();
            for run in runs {
                done.push(run.run().await?);
            }
            return Ok(sentence(&done));
        }
        let mut summary = String::new();
        for run in runs {
            let description = format!(
                "Undo my {} of {} ({})",
                run.entry.what,
                run.entry.label,
                match &run.entry.kind {
                    UndoKind::Content {
                        before: Some(_), ..
                    } => "put the earlier text back",
                    UndoKind::Content { before: None, .. } => "remove the file I created",
                    UndoKind::Moved { .. } => "move it back",
                    UndoKind::Trashed { .. } => from_bin.as_str(),
                    UndoKind::Folders { .. } => "remove the folder I made",
                }
            );
            let action = PendingAction::new(
                "undo_change",
                ctx.with_trust_reason(&description),
                move |_| async move { run.run().await },
            );
            summary = ctx.stage(action)?;
        }
        Ok(summary)
    }
}

/// "Undid the edit of a.txt." / "Undid the edit of a.txt, and moved b back to its old place."
fn sentence(done: &[String]) -> String {
    let mut parts = done.iter();
    let mut out = String::new();
    if let Some(first) = parts.next() {
        let mut chars = first.chars();
        if let Some(c) = chars.next() {
            out.extend(c.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    for p in parts {
        out.push_str(", then ");
        out.push_str(p);
    }
    out.push('.');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn journal_is_bounded_and_cleans_up() {
        let tmp = TempDir::new("undo-journal");
        let dir = tmp.path().join("undo");
        let j = UndoJournal::new(dir.clone());
        for i in 0..(MAX_ENTRIES + 5) {
            let prior = j.save_before(Some(format!("v{i}").as_bytes()));
            j.record_content(prior, Path::new("/x/a"), "a", "edit", b"new");
        }
        assert_eq!(j.len(), MAX_ENTRIES);
        // Old copies were deleted with their entries.
        let files = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(files, MAX_ENTRIES);
        j.clear();
        assert_eq!(j.len(), 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // A dropped prior leaves nothing behind.
        drop(j.save_before(Some(b"x")));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn journal_limits_total_size_and_file_size() {
        let tmp = TempDir::new("undo-size");
        let j = UndoJournal::new(tmp.path().join("undo"));
        let big = vec![b'x'; MAX_SNAPSHOT_FILE];
        for _ in 0..12 {
            let prior = j.save_before(Some(&big));
            j.record_content(prior, Path::new("/x/a"), "a", "edit", b"n");
        }
        assert!(j.len() <= (MAX_SNAPSHOT_BYTES / MAX_SNAPSHOT_FILE as u64) as usize);
        // Too large to save: no entry, so no false promise of an undo.
        let before = j.len();
        let huge = vec![b'x'; MAX_SNAPSHOT_FILE + 1];
        let prior = j.save_before(Some(&huge));
        j.record_content(prior, Path::new("/x/b"), "b", "edit", b"n");
        assert_eq!(j.len(), before);
        // A new file needs no copy.
        let prior = j.save_before(None);
        j.record_content(prior, Path::new("/x/c"), "c", "write", b"n");
        assert_eq!(j.len(), before + 1);
    }

    #[cfg(unix)]
    #[test]
    fn journal_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("undo-private");
        let dir = tmp.path().join("undo");
        let j = UndoJournal::new(dir.clone());
        let prior = j.save_before(Some(b"secret"));
        j.record_content(prior, Path::new("/x/a"), "a", "edit", b"n");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(mode(&file), 0o600);
    }

    #[test]
    fn latest_filters_by_path_and_goes_newest_first() {
        let tmp = TempDir::new("undo-latest");
        let j = UndoJournal::new(tmp.path().join("undo"));
        j.record_move(Path::new("/h/a"), Path::new("/h/b"), "b");
        j.record_trash(Path::new("/h/c"), None, "c");
        let all = j.latest(None, 5);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].label, "c");
        // A moved file is found under its old and its new name.
        assert_eq!(j.latest(Some(Path::new("/h/a")), 5).len(), 1);
        assert_eq!(j.latest(Some(Path::new("/h/b")), 5).len(), 1);
        assert_eq!(j.latest(Some(Path::new("/h/zzz")), 5).len(), 0);
        assert_eq!(j.latest(None, 1).len(), 1);
    }

    #[test]
    fn the_entries_of_one_deed_come_back_together_the_first_one_last() {
        let tmp = TempDir::new("undo-group");
        let j = UndoJournal::new(tmp.path().join("undo"));
        j.record_trash(Path::new("/h/older"), None, "older");
        let group = j.new_group();
        j.record_care_trash(Path::new("/A/Slack.app"), None, "Slack", group, "uninstall");
        j.record_care_trash(
            Path::new("/L/one"),
            None,
            "leftover one",
            group,
            "uninstall",
        );
        j.record_care_trash(
            Path::new("/L/two"),
            None,
            "leftover two",
            group,
            "uninstall",
        );
        j.record_trash(Path::new("/h/newer"), None, "newer");
        let labels =
            |count| -> Vec<String> { j.latest(None, count).into_iter().map(|e| e.label).collect() };
        assert_eq!(labels(1), ["newer"]);
        // "Undo that" after the uninstall: the whole deed is one change, the app comes last.
        assert_eq!(
            labels(2),
            ["newer", "leftover two", "leftover one", "Slack"]
        );
        assert_eq!(labels(3).len(), 5);
        // Asking about one of its files finds the deed as a whole.
        let only = j.latest(Some(Path::new("/L/one")), 1);
        assert_eq!(only.len(), 3);
        assert_eq!(only[2].label, "Slack");
        // The groups of two deeds are told apart.
        assert_ne!(group, j.new_group());
    }

    #[test]
    fn an_item_that_left_the_trash_is_not_promised_to_be_there() {
        use super::super::file_ops::FileEnv;
        let tmp = TempDir::new("undo-emptied");
        let root = super::super::platform_paths::canonicalize(tmp.path()).unwrap();
        let env = FileEnv::new(&root, &[], root.join("backups"));
        let bin = trash_name();
        let entry = |trashed: Option<PathBuf>| UndoEntry {
            id: 1,
            kind: UndoKind::Trashed {
                trashed: trashed.map(TrashPlace::Path),
            },
            path: root.join("Slack.app"),
            label: "Slack".into(),
            what: "uninstall",
            snapshot_bytes: 0,
            group: Some(1),
        };
        // It was put at a known place in the Trash, and that place is empty now.
        let said = undo_blocking(&env, &entry(Some(root.join("Trash/gone"))), false).unwrap();
        assert_eq!(
            said,
            format!("I cannot put Slack back: it is no longer in the {bin} where I put it")
        );
        // Nobody knows where it went: say where to look.
        let said = undo_blocking(&env, &entry(None), false).unwrap();
        let look = if cfg!(target_os = "macos") {
            format!("It should still be in the {bin}, named Slack.app")
        } else {
            format!("I could not confirm that it went to the {bin}")
        };
        assert!(said.contains(&look), "{said}");
        // Still there: put back.
        std::fs::create_dir_all(root.join("Trash/here")).unwrap();
        let said = undo_blocking(&env, &entry(Some(root.join("Trash/here"))), false).unwrap();
        assert_eq!(said, format!("put Slack back from the {bin}"));
        assert!(root.join("Slack.app").exists());
        // A launch agent is only read at login.
        std::fs::create_dir_all(root.join("Trash/agent")).unwrap();
        let mut agent = entry(Some(root.join("Trash/agent")));
        agent.path = root.join("Library/LaunchAgents/x.plist");
        agent.label = "Slack leftover LaunchAgents/x.plist".into();
        let said = undo_blocking(&env, &agent, false).unwrap();
        assert_eq!(
            said,
            format!(
                "put Slack leftover LaunchAgents/x.plist back from the {bin}; it starts again at next login"
            )
        );
    }

    #[test]
    fn sentence_reads_well() {
        assert_eq!(
            sentence(&["undid the edit of a".into()]),
            "Undid the edit of a."
        );
        assert_eq!(
            sentence(&["undid the edit of a".into(), "moved b back".into()]),
            "Undid the edit of a, then moved b back."
        );
    }
}
