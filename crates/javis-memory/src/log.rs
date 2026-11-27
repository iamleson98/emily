//! Append-only JSONL log of past conversation turns.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::bm25::Bm25Index;
use crate::error::MemoryError;
use crate::store::redact_secrets;

/// How many trailing records `search` considers.
const SEARCH_WINDOW: usize = 2000;
/// Chunk size when reading the file backwards.
const TAIL_CHUNK: u64 = 64 * 1024;

/// One completed user/assistant exchange.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    /// Session the turn belongs to.
    pub session_id: String,
    /// When the turn completed.
    pub at: DateTime<Utc>,
    /// What the user said.
    pub user: String,
    /// What the assistant answered.
    pub assistant: String,
}

/// Handle to the JSONL conversation log. `Send + Sync`.
#[derive(Debug)]
pub struct ConversationLog {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl ConversationLog {
    /// Prepare the log at `path`, creating parent directories. The file itself is created
    /// lazily on the first append.
    pub fn open(path: &Path) -> Result<Self, MemoryError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| MemoryError::io(parent, e))?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            write_lock: Mutex::new(()),
        })
    }

    /// Append one record as a single JSON line.
    ///
    /// Substrings that look like secrets (API keys, long hex or base64-like tokens, private key
    /// headers; see [`crate::redact_secrets`]) are replaced with `[redacted]` before writing.
    pub fn append(&self, rec: &TurnRecord) -> Result<(), MemoryError> {
        let rec = TurnRecord {
            user: redact_secrets(&rec.user),
            assistant: redact_secrets(&rec.assistant),
            ..rec.clone()
        };
        let mut line = serde_json::to_vec(&rec)?;
        line.push(b'\n');
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| MemoryError::io(&self.path, e))?;
        file.write_all(&line)
            .map_err(|e| MemoryError::io(&self.path, e))
    }

    /// BM25 search over the last 2000 records, best match first (ties favour newer turns).
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<TurnRecord>, MemoryError> {
        let mut records = self.recent(SEARCH_WINDOW)?;
        records.reverse(); // newest first so ties prefer recent turns
        let index = Bm25Index::new(
            records
                .iter()
                .map(|r| format!("{} {}", r.user, r.assistant)),
        );
        Ok(index
            .rank(query, limit)
            .into_iter()
            .filter_map(|(i, _)| records.get(i).cloned())
            .collect())
    }

    /// Drop every record older than `cutoff`, streaming the file (constant memory) into a
    /// temp file that atomically replaces it. Lines that cannot be parsed are kept. With
    /// `dry_run` nothing is written. Returns `(kept, removed)` record counts.
    pub fn prune_older_than(
        &self,
        cutoff: DateTime<Utc>,
        dry_run: bool,
    ) -> Result<(usize, usize), MemoryError> {
        use std::io::{BufRead, BufReader, BufWriter};
        #[derive(Deserialize)]
        struct AtOnly {
            at: DateTime<Utc>,
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(MemoryError::io(&self.path, e)),
        };
        let tmp = self.path.with_extension("jsonl.prune.tmp");
        let mut out = if dry_run {
            None
        } else {
            Some(BufWriter::new(
                std::fs::File::create(&tmp).map_err(|e| MemoryError::io(&tmp, e))?,
            ))
        };
        let (mut kept, mut removed) = (0usize, 0usize);
        let result = (|| -> std::io::Result<()> {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let old = serde_json::from_slice::<AtOnly>(&line).is_ok_and(|r| r.at < cutoff);
                if old {
                    removed += 1;
                    continue;
                }
                kept += 1;
                if let Some(w) = out.as_mut() {
                    w.write_all(&line)?;
                    if !line.ends_with(b"\n") {
                        w.write_all(b"\n")?;
                    }
                }
            }
            if let Some(mut w) = out.take() {
                w.flush()?;
                w.get_ref().sync_all()?;
            }
            Ok(())
        })();
        if dry_run {
            return result
                .map(|()| (kept, removed))
                .map_err(|e| MemoryError::io(&self.path, e));
        }
        match result.and_then(|()| {
            if removed == 0 {
                std::fs::remove_file(&tmp)
            } else {
                std::fs::rename(&tmp, &self.path)
            }
        }) {
            Ok(()) => Ok((kept, removed)),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                Err(MemoryError::io(&self.path, e))
            }
        }
    }

    /// The last `n` records in chronological order (oldest first). Only the tail of the file is
    /// read, so this stays cheap for very large logs. Malformed lines are skipped.
    pub fn recent(&self, n: usize) -> Result<Vec<TurnRecord>, MemoryError> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(MemoryError::io(&self.path, e)),
        };
        let io = |e| MemoryError::io(&self.path, e);
        let mut pos = file.metadata().map_err(io)?.len();
        let mut buf: Vec<u8> = Vec::new();
        // Read backwards until the buffer holds more than `n` newlines (so the first segment is
        // the only possibly-partial line) or we reach the start of the file.
        while pos > 0 && buf.iter().filter(|&&b| b == b'\n').count() <= n {
            let step = pos.min(TAIL_CHUNK);
            pos -= step;
            file.seek(SeekFrom::Start(pos)).map_err(io)?;
            let mut chunk = vec![0u8; step as usize];
            file.read_exact(&mut chunk).map_err(io)?;
            chunk.extend_from_slice(&buf);
            buf = chunk;
        }
        let mut segments: Vec<&[u8]> = buf.split(|&b| b == b'\n').collect();
        if pos > 0 && !segments.is_empty() {
            segments.remove(0); // possibly cut in the middle
        }
        let mut records: Vec<TurnRecord> = segments
            .into_iter()
            .filter(|s| !s.iter().all(u8::is_ascii_whitespace))
            .filter_map(|s| match serde_json::from_slice::<TurnRecord>(s) {
                Ok(r) => Some(r),
                Err(e) => {
                    tracing::warn!(path = %self.path.display(), error = %e, "skipping malformed conversation log line");
                    None
                }
            })
            .collect();
        if records.len() > n {
            records.drain(..records.len() - n);
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use chrono::TimeZone;

    fn rec(i: u32, user: &str, assistant: &str) -> TurnRecord {
        TurnRecord {
            session_id: "s1".into(),
            at: Utc.with_ymd_and_hms(2026, 11, 26, 10, 0, i % 60).unwrap(),
            user: user.into(),
            assistant: assistant.into(),
        }
    }

    #[test]
    fn prune_drops_old_records_and_keeps_the_rest() {
        let dir = TempDir::new();
        let path = dir.path().join("c.jsonl");
        let log = ConversationLog::open(&path).unwrap();
        let mut old = rec(1, "ancient", "x");
        old.at = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
        log.append(&old).unwrap();
        log.append(&rec(2, "recent", "y")).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        let cutoff = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(log.prune_older_than(cutoff, true).unwrap(), (2, 1));
        assert_eq!(log.recent(10).unwrap().len(), 2); // dry run changed nothing
        assert_eq!(log.prune_older_than(cutoff, false).unwrap(), (2, 1));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("ancient") && text.contains("recent") && text.contains("not json"));
        assert_eq!(log.prune_older_than(cutoff, false).unwrap(), (2, 0));
        log.append(&rec(3, "after", "z")).unwrap();
        assert_eq!(log.recent(10).unwrap().len(), 2);
    }

    #[test]
    fn append_redacts_secrets() {
        let dir = TempDir::new();
        let log = ConversationLog::open(&dir.path().join("c.jsonl")).unwrap();
        log.append(&rec(
            1,
            "my key is sk-abcdefghijklmnopqrstuvwxyz123456 ok",
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789 and AKIAABCDEFGHIJKLMNOP done",
        ))
        .unwrap();
        log.append(&rec(2, "nothing secret here", "fine")).unwrap();
        let all = log.recent(5).unwrap();
        assert_eq!(all[0].user, "my key is [redacted] ok");
        assert_eq!(all[0].assistant, "token [redacted] and [redacted] done");
        assert_eq!(all[1].user, "nothing secret here");
        let raw = std::fs::read_to_string(dir.path().join("c.jsonl")).unwrap();
        assert!(!raw.contains("sk-abc") && !raw.contains("AKIA"));
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = TempDir::new();
        let log = ConversationLog::open(&dir.path().join("sub/conversations.jsonl")).unwrap();
        assert!(log.recent(5).unwrap().is_empty());
        assert!(log.search("x", 5).unwrap().is_empty());
    }

    #[test]
    fn append_and_recent_in_order() {
        let dir = TempDir::new();
        let log = ConversationLog::open(&dir.path().join("c.jsonl")).unwrap();
        for i in 0..5 {
            log.append(&rec(i, &format!("question {i}\nwith newline"), "answer"))
                .unwrap();
        }
        let last = log.recent(3).unwrap();
        assert_eq!(last.len(), 3);
        assert_eq!(last[0].user, "question 2\nwith newline");
        assert_eq!(last[2].user, "question 4\nwith newline");
        assert_eq!(log.recent(100).unwrap().len(), 5);
        assert!(log.recent(0).unwrap().is_empty());
    }

    #[test]
    fn recent_reads_tail_of_large_file() {
        let dir = TempDir::new();
        let log = ConversationLog::open(&dir.path().join("c.jsonl")).unwrap();
        let filler = "x".repeat(900);
        for i in 0..400 {
            log.append(&rec(i, &format!("turn-{i} {filler} ünï"), "ok"))
                .unwrap();
        }
        let last = log.recent(7).unwrap();
        assert_eq!(last.len(), 7);
        assert!(last[0].user.starts_with("turn-393 "));
        assert!(last[6].user.starts_with("turn-399 "));
        assert!(last[6].user.ends_with("ünï"));
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let dir = TempDir::new();
        let path = dir.path().join("c.jsonl");
        let log = ConversationLog::open(&path).unwrap();
        log.append(&rec(1, "first", "a")).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{not json\n\n")
            .unwrap();
        log.append(&rec(2, "second", "b")).unwrap();
        let all = log.recent(10).unwrap();
        assert_eq!(
            all.iter().map(|r| r.user.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    fn search_ranks_by_relevance() {
        let dir = TempDir::new();
        let log = ConversationLog::open(&dir.path().join("c.jsonl")).unwrap();
        log.append(&rec(1, "what is the weather in Hanoi", "Sunny, 30 degrees"))
            .unwrap();
        log.append(&rec(2, "recommend a pho restaurant", "Try Pho Gia Truyen"))
            .unwrap();
        log.append(&rec(
            3,
            "how do I reverse a vector in Rust",
            "Use .reverse()",
        ))
        .unwrap();
        let hits = log.search("pho restaurant", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].user.contains("pho"));
        assert_eq!(log.search("rust vector", 1).unwrap().len(), 1);
        assert!(log.search("quantum", 5).unwrap().is_empty());
    }
}
