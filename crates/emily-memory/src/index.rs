//! The derived SQLite index: a rebuildable cache of the markdown files.
//!
//! Tables: `docs` (parsed memories plus the file's mtime/size/hash used for reconciliation),
//! `fts` (FTS5 over title and content with the porter stemmer), `vectors` (normalized f32
//! embeddings keyed by content hash and model id) and `meta` (key/value, e.g. last tidy time).
//! Deleting the file is always safe: the store rebuilds it from the markdown at the next open.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::MemoryError;
use crate::model::{Lifecycle, Memory, MemoryKind};

/// Bump when the schema changes; a mismatch drops and rebuilds the whole index.
const SCHEMA_VERSION: i64 = 1;

/// What the index remembers about a memory file, to detect external edits cheaply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp {
    /// Modification time in nanoseconds since the epoch.
    pub mtime_ns: i64,
    /// File size in bytes.
    pub size: i64,
    /// Hash of the whole file text.
    pub file_hash: String,
}

/// A parsed memory row plus its embedding hash.
#[derive(Debug, Clone)]
pub struct Row {
    /// The memory.
    pub memory: Memory,
    /// The file stamp.
    pub stamp: FileStamp,
    /// Hash of the text that is embedded for this memory.
    pub emb_hash: String,
}

/// Handle to the SQLite file.
#[derive(Debug)]
pub struct Index {
    conn: Connection,
}

fn ts(t: DateTime<Utc>) -> i64 {
    t.timestamp()
}

fn from_ts(s: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(s, 0).unwrap_or_default()
}

impl Index {
    /// Open (creating or rebuilding as needed) the index at `path`. A corrupt or
    /// wrong-version file is deleted and recreated empty.
    pub fn open(path: &Path) -> Result<Self, MemoryError> {
        match Self::try_open(path) {
            Ok(i) => Ok(i),
            Err(e) => {
                tracing::warn!(error = %e, "memory index unusable; rebuilding it");
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let mut p = path.as_os_str().to_owned();
                    p.push(suffix);
                    let _ = std::fs::remove_file(p);
                }
                Self::try_open(path)
            }
        }
    }

    fn try_open(path: &Path) -> Result<Self, MemoryError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != SCHEMA_VERSION {
            conn.execute_batch(
                "DROP TABLE IF EXISTS fts; DROP TABLE IF EXISTS docs;
                 DROP TABLE IF EXISTS vectors; DROP TABLE IF EXISTS meta;",
            )?;
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS docs(
                 n INTEGER PRIMARY KEY,
                 id TEXT NOT NULL UNIQUE,
                 mtime_ns INTEGER NOT NULL, size INTEGER NOT NULL, file_hash TEXT NOT NULL,
                 emb_hash TEXT NOT NULL,
                 title TEXT NOT NULL, kind TEXT NOT NULL, pinned INTEGER NOT NULL,
                 created INTEGER NOT NULL, updated INTEGER NOT NULL,
                 valid_until INTEGER, superseded_by TEXT, retired INTEGER,
                 last_used INTEGER, use_count INTEGER NOT NULL DEFAULT 0,
                 content TEXT NOT NULL);
             CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(title, content, tokenize='porter unicode61');
             CREATE TABLE IF NOT EXISTS vectors(
                 hash TEXT NOT NULL, model TEXT NOT NULL, dim INTEGER NOT NULL, vec BLOB NOT NULL,
                 PRIMARY KEY(hash, model)) WITHOUT ROWID;",
        )?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self { conn })
    }

    /// Run `f` inside one transaction (rolled back on error).
    pub fn transaction<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// File stamps of every indexed memory, by id.
    pub fn stamps(&self) -> Result<HashMap<String, FileStamp>, MemoryError> {
        let mut st = self
            .conn
            .prepare_cached("SELECT id, mtime_ns, size, file_hash FROM docs")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                FileStamp {
                    mtime_ns: r.get(1)?,
                    size: r.get(2)?,
                    file_hash: r.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Load every indexed memory.
    pub fn load_all(&self) -> Result<Vec<Memory>, MemoryError> {
        let mut st = self.conn.prepare(
            "SELECT id, title, kind, content, pinned, created, updated, valid_until,
                    superseded_by, retired, last_used, use_count FROM docs",
        )?;
        let rows = st.query_map([], |r| {
            let kind: String = r.get(2)?;
            let opt = |i: usize| -> rusqlite::Result<Option<DateTime<Utc>>> {
                Ok(r.get::<_, Option<i64>>(i)?.map(from_ts))
            };
            Ok(Memory {
                id: r.get(0)?,
                title: r.get(1)?,
                kind: MemoryKind::parse(&kind).unwrap_or(MemoryKind::Fact),
                content: r.get(3)?,
                pinned: r.get::<_, i64>(4)? != 0,
                created: from_ts(r.get(5)?),
                updated: from_ts(r.get(6)?),
                life: Lifecycle {
                    valid_until: opt(7)?,
                    superseded_by: r.get(8)?,
                    retired: opt(9)?,
                    last_used: opt(10)?,
                    use_count: r.get::<_, i64>(11)?.try_into().unwrap_or(0),
                },
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Insert or replace a memory (and its FTS entry).
    pub fn put(&self, row: &Row) -> Result<(), MemoryError> {
        let m = &row.memory;
        self.remove(&m.id)?;
        self.conn.execute(
            "INSERT INTO docs(id, mtime_ns, size, file_hash, emb_hash, title, kind, pinned, created,
                 updated, valid_until, superseded_by, retired, last_used, use_count, content)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                m.id,
                row.stamp.mtime_ns,
                row.stamp.size,
                row.stamp.file_hash,
                row.emb_hash,
                m.title,
                m.kind.as_str(),
                i64::from(m.pinned),
                ts(m.created),
                ts(m.updated),
                m.life.valid_until.map(ts),
                m.life.superseded_by,
                m.life.retired.map(ts),
                m.life.last_used.map(ts),
                i64::from(m.life.use_count),
                m.content,
            ],
        )?;
        let n = self.conn.last_insert_rowid();
        self.conn.execute(
            "INSERT INTO fts(rowid, title, content) VALUES (?1, ?2, ?3)",
            params![n, m.title, m.content],
        )?;
        Ok(())
    }

    /// Remove a memory's row and FTS entry (no-op if absent).
    pub fn remove(&self, id: &str) -> Result<(), MemoryError> {
        let n: Option<i64> = self
            .conn
            .query_row("SELECT n FROM docs WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        if let Some(n) = n {
            self.conn.execute("DELETE FROM fts WHERE rowid = ?1", [n])?;
            self.conn.execute("DELETE FROM docs WHERE n = ?1", [n])?;
        }
        Ok(())
    }

    /// Update only the usage columns (no file rewrite).
    pub fn set_usage(
        &self,
        id: &str,
        last_used: DateTime<Utc>,
        use_count: u32,
    ) -> Result<(), MemoryError> {
        self.conn.execute(
            "UPDATE docs SET last_used = ?2, use_count = ?3 WHERE id = ?1",
            params![id, ts(last_used), i64::from(use_count)],
        )?;
        Ok(())
    }

    /// Update the stored stamp after a file was rewritten without a content change.
    pub fn set_stamp(&self, id: &str, stamp: &FileStamp) -> Result<(), MemoryError> {
        self.conn.execute(
            "UPDATE docs SET mtime_ns = ?2, size = ?3, file_hash = ?4 WHERE id = ?1",
            params![id, stamp.mtime_ns, stamp.size, stamp.file_hash],
        )?;
        Ok(())
    }

    /// FTS5 BM25 search for a prepared `MATCH` expression. Returns `(id, bm25)` best first;
    /// bm25 is negated so that larger is better. The title is weighted 3x the content.
    pub fn fts_search(&self, expr: &str, limit: usize) -> Result<Vec<(String, f32)>, MemoryError> {
        let mut st = self.conn.prepare_cached(
            "SELECT d.id, -bm25(fts, 3.0, 1.0) AS score FROM fts
             JOIN docs d ON d.n = fts.rowid
             WHERE fts MATCH ?1 ORDER BY bm25(fts, 3.0, 1.0) LIMIT ?2",
        )?;
        let rows = st.query_map(params![expr, limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)? as f32))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Ids and embedding hashes of memories that have no vector for `model` yet.
    pub fn missing_vectors(&self, model: &str) -> Result<Vec<(String, String)>, MemoryError> {
        let mut st = self.conn.prepare(
            "SELECT d.id, d.emb_hash FROM docs d
             WHERE NOT EXISTS (SELECT 1 FROM vectors v WHERE v.hash = d.emb_hash AND v.model = ?1)",
        )?;
        let rows = st.query_map([model], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Store a normalized vector.
    pub fn put_vector(&self, hash: &str, model: &str, vec: &[f32]) -> Result<(), MemoryError> {
        let mut blob = Vec::with_capacity(vec.len() * 4);
        for x in vec {
            blob.extend_from_slice(&x.to_le_bytes());
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO vectors(hash, model, dim, vec) VALUES (?1,?2,?3,?4)",
            params![hash, model, vec.len() as i64, blob],
        )?;
        Ok(())
    }

    /// Every `(memory id, vector)` for `model` whose dimension equals `dim`.
    pub fn load_vectors(
        &self,
        model: &str,
        dim: usize,
    ) -> Result<Vec<(String, Vec<f32>)>, MemoryError> {
        let mut st = self.conn.prepare(
            "SELECT d.id, v.vec FROM docs d JOIN vectors v ON v.hash = d.emb_hash
             WHERE v.model = ?1 AND v.dim = ?2",
        )?;
        let rows = st.query_map(params![model, dim as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, blob) = row?;
            let v: Vec<f32> = blob
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            if v.len() == dim {
                out.push((id, v));
            }
        }
        Ok(out)
    }

    /// Drop vectors no memory refers to any more (edited or deleted memories, old models).
    pub fn gc_vectors(&self, keep_model: Option<&str>) -> Result<usize, MemoryError> {
        let n = self.conn.execute(
            "DELETE FROM vectors WHERE hash NOT IN (SELECT emb_hash FROM docs)
                OR (?1 IS NOT NULL AND model <> ?1)",
            [keep_model],
        )?;
        Ok(n)
    }

    /// Read a meta value.
    pub fn meta(&self, key: &str) -> Result<Option<String>, MemoryError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Write a meta value.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), MemoryError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }
}
