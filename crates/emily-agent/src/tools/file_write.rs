//! Writing a whole file: the one place that resolves the target, checks it again under the lock,
//! backs the old file up, keeps the undo journal in step and writes. `write_file` and `make_pdf`
//! both end here.
//!
//! A write is either *direct* (a workspace-relative path that lands in the workspace: done at
//! once) or staged for the user's yes (anywhere else under home, with a backup of what it
//! replaces). Only a tool with home reach ([`FileOps`]) can do the second kind.

use std::path::{Path, PathBuf};

use super::ToolContext;
use super::file_ops::{EDIT_LOCK, FileOps, Mode, change_file, resolve_user_path};
use super::files::{resolve_for_write, write_atomic};
use super::platform_paths::is_workspace_relative;
use super::undo::UndoJournal;
use crate::error::AgentError;

fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

/// Where a write goes.
pub(crate) struct WriteTarget {
    /// The resolved file.
    pub full: PathBuf,
    /// Whether it happens at once (in the workspace) rather than after the user's yes.
    pub direct: bool,
}

/// May the write replace a file that is already there?
#[derive(Clone, Copy)]
pub(crate) enum Replace {
    /// Yes: the old file is kept for `undo_change` (and backed up outside the workspace).
    Allow,
    /// No: fail with this message.
    Refuse(&'static str),
}

/// What a write did.
pub(crate) struct Written {
    /// A file was replaced.
    pub existed: bool,
    /// The undo journal can bring the earlier state back.
    pub journaled: bool,
}

/// Resolve where `rel` is written: a workspace path for a tool without home reach, otherwise
/// under the rules of [`FileOps`].
pub(crate) fn write_target(
    ops: Option<&FileOps>,
    ctx: &ToolContext,
    rel: &str,
) -> Result<WriteTarget, AgentError> {
    match ops {
        None => Ok(WriteTarget {
            full: resolve_for_write(&ctx.workspace, rel)?,
            direct: true,
        }),
        Some(ops) => {
            let r = ops.resolve(ctx, rel, Mode::Write)?;
            // At once only when the *input* is workspace-relative and lands in the workspace. A
            // `~/…` or absolute path that happens to resolve inside it is staged.
            Ok(WriteTarget {
                direct: r.in_workspace && is_workspace_relative(rel),
                full: r.full,
            })
        }
    }
}

/// After the user's yes: the same path still resolves to the same file under the same rules (a
/// link may have appeared since).
pub(crate) fn recheck_target(
    ops: &FileOps,
    workspace: &Path,
    full: &Path,
) -> Result<(), AgentError> {
    let again = resolve_user_path(&full.to_string_lossy(), workspace, ops.env(), Mode::Write)?;
    if again.full == full {
        Ok(())
    } else {
        Err(err("the file's location changed since I asked"))
    }
}

/// Put `bytes` at `full`. Under [`EDIT_LOCK`] the target is looked at again: it must be a regular
/// file or nothing, and `replace` is applied to what is really there now. A staged write
/// (`!direct`) first copies an existing file to the backup folder. The journal learns about it
/// unless the file it replaces is too big to keep a copy of (undo would delete it).
pub(crate) async fn write_bytes(
    ops: Option<&FileOps>,
    full: &Path,
    bytes: Vec<u8>,
    label: &str,
    replace: Replace,
    direct: bool,
) -> Result<Written, AgentError> {
    let (full, label) = (full.to_path_buf(), label.to_owned());
    let journal = ops.map(|o| std::sync::Arc::clone(o.journal()));
    let backup_env = ops
        .filter(|_| !direct)
        .map(|o| std::sync::Arc::clone(o.env()));
    tokio::task::spawn_blocking(move || {
        // Taken on the blocking thread: waiting for it never stalls the async runtime.
        let _guard = EDIT_LOCK.blocking_lock();
        let existed = match full.symlink_metadata() {
            Ok(m) if !m.is_file() => return Err(err("that path is not a regular file")),
            Ok(_) => true,
            Err(_) => false,
        };
        if let (true, Replace::Refuse(why)) = (existed, replace) {
            return Err(err(why));
        }
        let before = existed.then(|| UndoJournal::read_current(&full)).flatten();
        let journal = journal.filter(|_| !existed || before.is_some());
        let prior = journal.as_ref().map(|j| j.save_before(before.as_deref()));
        match &backup_env {
            Some(env) => {
                change_file(env, &full, &bytes)?;
            }
            None => write_atomic(&full, &bytes)?,
        }
        let journaled = match (&journal, prior) {
            (Some(j), Some(prior)) => {
                j.record_content(prior, &full, &label, "write", &bytes);
                true
            }
            _ => false,
        };
        Ok(Written { existed, journaled })
    })
    .await
    .map_err(|e| err(format!("write failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[tokio::test]
    async fn a_refused_replace_is_decided_at_the_write_not_before() {
        let tmp = TempDir::new("fw-refuse");
        let target = tmp.path().join("a.pdf");
        // The file appears after the caller looked: the write still refuses and keeps it.
        std::fs::write(&target, b"theirs").unwrap();
        let refused = write_bytes(
            None,
            &target,
            b"mine".to_vec(),
            "a.pdf",
            Replace::Refuse("exists"),
            true,
        )
        .await;
        assert_eq!(refused.err().unwrap().to_string(), "exists");
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
        // Allowed, it replaces; nothing is journaled without a journal.
        let done = write_bytes(
            None,
            &target,
            b"mine".to_vec(),
            "a.pdf",
            Replace::Allow,
            true,
        )
        .await
        .unwrap();
        assert!(done.existed && !done.journaled);
        assert_eq!(std::fs::read(&target).unwrap(), b"mine");
        // A new file is written whichever rule applies.
        let fresh = tmp.path().join("sub/b.pdf");
        let done = write_bytes(
            None,
            &fresh,
            b"x".to_vec(),
            "b.pdf",
            Replace::Refuse("exists"),
            true,
        )
        .await
        .unwrap();
        assert!(!done.existed);
        assert_eq!(std::fs::read(&fresh).unwrap(), b"x");
    }

    #[tokio::test]
    async fn only_a_regular_file_is_replaced() {
        let tmp = TempDir::new("fw-dir");
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        let e = write_bytes(None, &dir, b"x".to_vec(), "d", Replace::Allow, true)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("not a regular file"), "{e}");
    }

    #[tokio::test]
    async fn two_writers_cannot_both_create_a_file_that_may_not_be_replaced() {
        let tmp = TempDir::new("fw-race");
        let target = tmp.path().join("a.pdf");
        let attempts = (0..8).map(|i| {
            let target = target.clone();
            async move {
                write_bytes(
                    None,
                    &target,
                    vec![i as u8],
                    "a.pdf",
                    Replace::Refuse("exists"),
                    true,
                )
                .await
            }
        });
        let results = futures::future::join_all(attempts).await;
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    }
}
