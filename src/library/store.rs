//! The library's SQLite store. Every SQL statement in the library lives here.
//!
//! Facts (irreplaceable): `prompt` (the library's own copy of each dictation),
//! `source_presence`/`source_scan` (what the deletion rule needs), `owner_action`
//! (append-only; the database itself refuses UPDATE and DELETE on it) and
//! `chapter_seal` (chapter bounds that never move once closed).
//! Caches (deleting them only costs recompute): `embedding`.
//! The directory is 0700 and every file in it 0600.

use super::types::{PromptId, Span};
use anyhow::Context;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: i64 = 1;

pub const STATE_LIVE: i64 = 0;
/// The owner chose `Forget`: text erased, id kept so a re-sync never resurrects it.
pub const STATE_FORGOTTEN: i64 = 1;
/// Mirrored a delete made in Bolo (D6): same treatment as forgotten.
pub const STATE_PURGED: i64 = 2;
/// A dictation made into the library's own search box: never a prompt.
pub const STATE_IGNORED: i64 = 3;

pub struct Store {
    conn: Connection,
    dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PromptRow {
    pub rowid: i64,
    pub id: PromptId,
    pub source: String,
    pub ts: u64,
    pub kind: String,
    pub text: String,
    pub duration_s: Option<f64>,
    pub image_count: u32,
    pub redacted: bool,
}

pub struct NewPrompt<'a> {
    pub id: PromptId,
    pub source: &'a str,
    pub ts: u64,
    pub kind: &'a str,
    pub text: &'a str,
    pub duration_s: Option<f64>,
    pub bolo_id: Option<&'a str>,
    pub image_count: u32,
    pub state: i64,
}

#[derive(Clone, Debug)]
pub struct ActionRow {
    pub id: i64,
    pub ts: u64,
    pub origin: String,
    pub kind: String,
    pub body: serde_json::Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Absence {
    pub syncs: u32,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seal {
    pub project: String,
    pub seq: u32,
    pub start_ts: u64,
    pub end_ts: u64,
    pub sealed_at: u64,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS prompt (
    rowid INTEGER PRIMARY KEY AUTOINCREMENT,
    id BLOB NOT NULL UNIQUE,
    source TEXT NOT NULL,
    ts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    duration_s REAL,
    bolo_id TEXT,
    image_count INTEGER NOT NULL DEFAULT 0,
    state INTEGER NOT NULL DEFAULT 0,
    redacted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS prompt_ts ON prompt(ts);
CREATE INDEX IF NOT EXISTS live_prompt_source ON prompt(source) WHERE state = 0;
CREATE VIRTUAL TABLE IF NOT EXISTS prompt_fts USING fts5(text, tokenize='trigram');
CREATE TABLE IF NOT EXISTS source_presence (
    prompt_id BLOB NOT NULL,
    source TEXT NOT NULL,
    absent_syncs INTEGER NOT NULL,
    absent_size INTEGER NOT NULL,
    absent_mtime INTEGER NOT NULL,
    PRIMARY KEY (prompt_id, source)
);
CREATE TABLE IF NOT EXISTS source_scan (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    at INTEGER NOT NULL,
    rows_seen INTEGER NOT NULL,
    skipped INTEGER NOT NULL,
    size INTEGER,
    mtime INTEGER,
    missing INTEGER NOT NULL,
    outcome TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS owner_action (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    origin TEXT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS owner_action_no_update BEFORE UPDATE ON owner_action
BEGIN SELECT RAISE(ABORT, 'owner_action is append-only'); END;
CREATE TRIGGER IF NOT EXISTS owner_action_no_delete BEFORE DELETE ON owner_action
BEGIN SELECT RAISE(ABORT, 'owner_action is append-only'); END;
CREATE TABLE IF NOT EXISTS chapter_seal (
    project TEXT NOT NULL,
    seq INTEGER NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    sealed_at INTEGER NOT NULL,
    PRIMARY KEY (project, seq)
);
CREATE TABLE IF NOT EXISTS embedding (
    hash BLOB NOT NULL,
    fp TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vec BLOB NOT NULL,
    PRIMARY KEY (hash, fp)
);
CREATE TABLE IF NOT EXISTS gold_sample (
    prompt_id BLOB PRIMARY KEY,
    month TEXT NOT NULL,
    seq INTEGER NOT NULL,
    chosen_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS ignore_window (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL
);
";

fn private_dir(dir: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Held while a sync runs, see [`Store::sync_lock`].
pub struct SyncLock(File);

impl Drop for SyncLock {
    fn drop(&mut self) {
        // Closing the file is not enough: a program that another thread is
        // just starting has a copy of it, which would keep the lock.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Store {
    pub fn db_path(dir: &Path) -> PathBuf {
        dir.join("library.sqlite")
    }

    pub fn open(dir: &Path) -> anyhow::Result<Store> {
        private_dir(dir)?;
        let path = Self::db_path(dir);
        // Created 0600 before SQLite opens it; its -wal and -shm files copy the mode.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        let store = Store {
            conn,
            dir: dir.to_path_buf(),
        };
        let version = store.meta("schema_version")?;
        match version.as_deref() {
            None => store.set_meta("schema_version", &SCHEMA_VERSION.to_string())?,
            Some(v) if v.parse::<i64>().is_ok_and(|v| v <= SCHEMA_VERSION) => {}
            Some(v) => anyhow::bail!("library store is from a newer Bolo (schema {v})"),
        }
        store.tighten_permissions()?;
        Ok(store)
    }

    /// Opens an existing store without the ability to change it (for `--dry-run`).
    pub fn open_readonly(dir: &Path) -> anyhow::Result<Option<Store>> {
        let path = Self::db_path(dir);
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Some(Store {
            conn,
            dir: dir.to_path_buf(),
        }))
    }

    /// Every file in the store directory is owner-only.
    pub fn tighten_permissions(&self) -> anyhow::Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(())
    }

    /// Serialize scans across standalone CLI processes and the dashboard helper.
    /// The lock ends with the returned guard, and with the process.
    pub fn sync_lock(dir: &Path, nonblocking: bool) -> anyhow::Result<Option<SyncLock>> {
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("sync.lock"))?;
        let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
        loop {
            // The lock file remains open while the returned guard is held.
            if unsafe { libc::flock(lock.as_raw_fd(), flags) } == 0 {
                return Ok(Some(SyncLock(lock)));
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock if nonblocking => return Ok(None),
                _ => return Err(error.into()),
            }
        }
    }

    pub fn meta(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- prompts ----

    /// Insert-or-ignore by id. Returns whether a new row was stored.
    pub fn insert_prompt(&mut self, p: &NewPrompt) -> anyhow::Result<bool> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO prompt(id, source, ts, kind, text, duration_s, bolo_id, image_count, state)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                p.id.as_bytes().as_slice(),
                p.source,
                p.ts as i64,
                p.kind,
                p.text,
                p.duration_s,
                p.bolo_id,
                p.image_count,
                p.state
            ],
        )?;
        if n == 1 && p.state == STATE_LIVE {
            let rowid = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO prompt_fts(rowid, text) VALUES(?1, ?2)",
                params![rowid, p.text],
            )?;
        }
        tx.commit()?;
        Ok(n == 1)
    }

    pub fn known_prompt_ids(&self) -> anyhow::Result<std::collections::HashSet<PromptId>> {
        let mut stmt = self.conn.prepare("SELECT id FROM prompt")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, Vec<u8>>(0))?
            .filter_map(|b| b.ok().and_then(|b| PromptId::from_bytes(&b)))
            .collect();
        Ok(ids)
    }

    pub fn live_sources(&self) -> anyhow::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT source FROM prompt WHERE state = 0")?;
        let sources = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(sources)
    }

    pub fn live_prompt_ids(&self, source: &str) -> anyhow::Result<Vec<PromptId>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM prompt WHERE state = 0 AND source = ?1")?;
        let ids = stmt
            .query_map([source], |row| row.get::<_, Vec<u8>>(0))?
            .map(|id| PromptId::from_bytes(&id?).context("invalid prompt id in the store"))
            .collect::<anyhow::Result<_>>()?;
        Ok(ids)
    }

    /// Live prompts, oldest first.
    pub fn live_prompts(&self) -> anyhow::Result<Vec<PromptRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT rowid, id, source, ts, kind, text, duration_s, image_count, redacted
             FROM prompt WHERE state = 0 ORDER BY ts, rowid",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let id: Vec<u8> = r.get(1)?;
                Ok(PromptRow {
                    rowid: r.get(0)?,
                    id: PromptId::from_bytes(&id).unwrap_or_else(|| PromptId::derive("", 0, "")),
                    source: r.get(2)?,
                    ts: r.get::<_, i64>(3)? as u64,
                    kind: r.get(4)?,
                    text: r.get(5)?,
                    duration_s: r.get(6)?,
                    image_count: r.get::<_, i64>(7)? as u32,
                    redacted: r.get::<_, i64>(8)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn prompt_by_id(&self, id: &PromptId) -> anyhow::Result<Option<PromptRow>> {
        Ok(self.live_prompts()?.into_iter().find(|p| &p.id == id))
    }

    /// Erases a prompt's text for good (`Forget`, or a mirrored Bolo delete). The row
    /// stays so a re-sync does not bring it back.
    pub fn erase_prompt(&mut self, id: &PromptId, state: i64) -> anyhow::Result<bool> {
        let tx = self.conn.transaction()?;
        let rowid: Option<i64> = tx
            .query_row(
                "SELECT rowid FROM prompt WHERE id = ?1 AND state = 0",
                [id.as_bytes().as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(rowid) = rowid else { return Ok(false) };
        tx.execute(
            "UPDATE prompt SET text = '', state = ?2 WHERE rowid = ?1",
            params![rowid, state],
        )?;
        tx.execute("DELETE FROM prompt_fts WHERE rowid = ?1", [rowid])?;
        tx.execute(
            "DELETE FROM source_presence WHERE prompt_id = ?1",
            [id.as_bytes().as_slice()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Blanks `span` of a prompt with spaces of the same byte length (D13: the text of
    /// a Noise segment is dropped), so every other offset stays valid.
    pub fn redact_span(&mut self, id: &PromptId, span: Span) -> anyhow::Result<bool> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT rowid, text FROM prompt WHERE id = ?1 AND state = 0",
                [id.as_bytes().as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((rowid, text)) = row else {
            return Ok(false);
        };
        let (s, e) = (span.start as usize, span.end as usize);
        if e > text.len() || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return Ok(false);
        }
        let mut blanked = String::with_capacity(text.len());
        blanked.push_str(&text[..s]);
        blanked.extend(std::iter::repeat_n(' ', e - s));
        blanked.push_str(&text[e..]);
        tx.execute(
            "UPDATE prompt SET text = ?2, redacted = 1 WHERE rowid = ?1",
            params![rowid, blanked],
        )?;
        tx.execute(
            "UPDATE prompt_fts SET text = ?2 WHERE rowid = ?1",
            params![rowid, blanked],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn count_by_state(&self) -> anyhow::Result<[u64; 4]> {
        let mut out = [0u64; 4];
        let mut stmt = self
            .conn
            .prepare("SELECT state, COUNT(*) FROM prompt GROUP BY state")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (s, n) = row?;
            if (0..4).contains(&s) {
                out[s as usize] = n as u64;
            }
        }
        Ok(out)
    }

    // ---- full-text search ----

    /// Prompts matching an FTS5 trigram `MATCH` expression.
    pub fn fts_search(&self, match_expr: &str) -> anyhow::Result<Vec<PromptId>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id FROM prompt_fts
             JOIN prompt p ON p.rowid = prompt_fts.rowid
             WHERE prompt_fts MATCH ?1 AND p.state = 0",
        )?;
        let rows = stmt
            .query_map(params![match_expr], |r| r.get::<_, Vec<u8>>(0))?
            .filter_map(|r| r.ok())
            .filter_map(|b| PromptId::from_bytes(&b))
            .collect();
        Ok(rows)
    }

    // ---- deletion-rule bookkeeping ----

    pub fn absences(
        &self,
        source: &str,
    ) -> anyhow::Result<std::collections::HashMap<PromptId, Absence>> {
        let mut stmt = self.conn.prepare(
            "SELECT prompt_id, absent_syncs, absent_size, absent_mtime FROM source_presence WHERE source = ?1",
        )?;
        let rows = stmt
            .query_map([source], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    Absence {
                        syncs: r.get::<_, i64>(1)? as u32,
                        size: r.get::<_, i64>(2)? as u64,
                        mtime: r.get(3)?,
                    },
                ))
            })?
            .filter_map(|r| r.ok())
            .filter_map(|(b, a)| PromptId::from_bytes(&b).map(|id| (id, a)))
            .collect();
        Ok(rows)
    }

    pub fn set_absence(&self, source: &str, id: &PromptId, a: Absence) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO source_presence(prompt_id, source, absent_syncs, absent_size, absent_mtime)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(prompt_id, source) DO UPDATE SET
               absent_syncs = excluded.absent_syncs, absent_size = excluded.absent_size,
               absent_mtime = excluded.absent_mtime",
            params![id.as_bytes().as_slice(), source, a.syncs, a.size as i64, a.mtime],
        )?;
        Ok(())
    }

    pub fn clear_absence(&self, source: &str, id: &PromptId) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM source_presence WHERE prompt_id = ?1 AND source = ?2",
            params![id.as_bytes().as_slice(), source],
        )?;
        Ok(())
    }

    pub fn clear_all_absences(&self, source: &str) -> anyhow::Result<()> {
        self.conn
            .execute("DELETE FROM source_presence WHERE source = ?1", [source])?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_scan(
        &self,
        source: &str,
        at: u64,
        rows_seen: usize,
        skipped: usize,
        stamp: Option<(u64, i64)>,
        missing: usize,
        outcome: &str,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO source_scan(source, at, rows_seen, skipped, size, mtime, missing, outcome)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                source,
                at as i64,
                rows_seen as i64,
                skipped as i64,
                stamp.map(|s| s.0 as i64),
                stamp.map(|s| s.1),
                missing as i64,
                outcome
            ],
        )?;
        Ok(())
    }

    pub fn last_scan(&self, source: &str) -> anyhow::Result<Option<(u64, String, usize)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT at, outcome, rows_seen FROM source_scan WHERE source = ?1 ORDER BY id DESC LIMIT 1",
                [source],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get::<_, i64>(2)? as usize)),
            )
            .optional()?)
    }

    // ---- owner actions (append-only) ----

    /// Appends several actions atomically (a cluster assignment is one decision).
    pub fn append_actions(
        &mut self,
        ts: u64,
        origin: &str,
        items: &[(String, serde_json::Value)],
    ) -> anyhow::Result<Vec<i64>> {
        let tx = self.conn.transaction()?;
        let mut ids = Vec::new();
        for (kind, body) in items {
            tx.execute(
                "INSERT INTO owner_action(ts, origin, kind, body) VALUES(?1, ?2, ?3, ?4)",
                params![ts as i64, origin, kind, body.to_string()],
            )?;
            ids.push(tx.last_insert_rowid());
        }
        tx.commit()?;
        Ok(ids)
    }

    pub fn actions(&self) -> anyhow::Result<Vec<ActionRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, ts, origin, kind, body FROM owner_action ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| {
                let body: String = r.get(4)?;
                Ok(ActionRow {
                    id: r.get(0)?,
                    ts: r.get::<_, i64>(1)? as u64,
                    origin: r.get(2)?,
                    kind: r.get(3)?,
                    body: serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // ---- chapter seals ----

    pub fn seals(&self) -> anyhow::Result<Vec<Seal>> {
        let mut stmt = self.conn.prepare(
            "SELECT project, seq, start_ts, end_ts, sealed_at FROM chapter_seal ORDER BY project, seq",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Seal {
                    project: r.get(0)?,
                    seq: r.get::<_, i64>(1)? as u32,
                    start_ts: r.get::<_, i64>(2)? as u64,
                    end_ts: r.get::<_, i64>(3)? as u64,
                    sealed_at: r.get::<_, i64>(4)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Insert-or-ignore: a closed chapter's bounds never change.
    pub fn insert_seal(&self, s: &Seal) -> anyhow::Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO chapter_seal(project, seq, start_ts, end_ts, sealed_at) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![s.project, s.seq, s.start_ts as i64, s.end_ts as i64, s.sealed_at as i64],
        )?;
        Ok(n == 1)
    }

    // ---- embedding cache ----

    pub fn cached_embeddings(
        &self,
        fp: &str,
    ) -> anyhow::Result<std::collections::HashMap<[u8; 16], Vec<u8>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT hash, vec FROM embedding WHERE fp = ?1")?;
        let rows = stmt
            .query_map([fp], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .filter_map(|r| r.ok())
            .filter_map(|(h, v)| <[u8; 16]>::try_from(h.as_slice()).ok().map(|h| (h, v)))
            .collect();
        Ok(rows)
    }

    pub fn put_embeddings(
        &mut self,
        fp: &str,
        dim: usize,
        items: &[([u8; 16], Vec<u8>)],
    ) -> anyhow::Result<()> {
        let tx = self.conn.transaction()?;
        for (hash, vec) in items {
            tx.execute(
                "INSERT OR REPLACE INTO embedding(hash, fp, dim, vec) VALUES(?1, ?2, ?3, ?4)",
                params![hash.as_slice(), fp, dim as i64, vec],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- gold sample ----

    pub fn gold_sample(&self) -> anyhow::Result<Vec<(PromptId, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT prompt_id, month FROM gold_sample ORDER BY seq")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?))
            })?
            .filter_map(|r| r.ok())
            .filter_map(|(b, m)| PromptId::from_bytes(&b).map(|id| (id, m)))
            .collect();
        Ok(rows)
    }

    pub fn set_gold_sample(
        &mut self,
        now: u64,
        items: &[(PromptId, String)],
    ) -> anyhow::Result<()> {
        let tx = self.conn.transaction()?;
        for (seq, (id, month)) in items.iter().enumerate() {
            tx.execute(
                "INSERT OR IGNORE INTO gold_sample(prompt_id, month, seq, chosen_at) VALUES(?1, ?2, ?3, ?4)",
                params![id.as_bytes().as_slice(), month, seq as i64, now as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---- search-box dictation windows ----

    pub fn add_ignore_window(&self, start: u64, end: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO ignore_window(start_ts, end_ts) VALUES(?1, ?2)",
            params![start as i64, end as i64],
        )?;
        Ok(())
    }

    /// Starts or extends the window that opened at `start`.
    pub fn touch_ignore_window(&self, start: u64, end: u64) -> anyhow::Result<()> {
        let n = self.conn.execute(
            "UPDATE ignore_window SET end_ts = MAX(end_ts, ?2) WHERE start_ts = ?1",
            params![start as i64, end as i64],
        )?;
        if n == 0 {
            self.add_ignore_window(start, end)?;
        }
        Ok(())
    }

    pub fn ignore_windows(&self) -> anyhow::Result<Vec<(u64, u64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT start_ts, end_ts FROM ignore_window")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn prune_ignore_windows(&self, before: u64) -> anyhow::Result<()> {
        self.conn.execute(
            "DELETE FROM ignore_window WHERE end_ts < ?1",
            [before as i64],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "bolo-lib-store-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_sync_lock_is_free_again_while_a_copy_of_its_file_is_open() {
        let dir = scratch("sync-lock");
        std::fs::create_dir_all(&dir).unwrap();
        let lock = Store::sync_lock(&dir, true).unwrap().unwrap();
        // A program that another thread is starting holds such a copy.
        let copy = lock.0.try_clone().unwrap();
        assert!(Store::sync_lock(&dir, true).unwrap().is_none());
        drop(lock);
        assert!(Store::sync_lock(&dir, true).unwrap().is_some());
        drop(copy);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn new_prompt<'a>(ts: u64, text: &'a str) -> NewPrompt<'a> {
        NewPrompt {
            id: PromptId::derive("mac", ts, text),
            source: "mac",
            ts,
            kind: "dictation",
            text,
            duration_s: Some(3.0),
            bolo_id: None,
            image_count: 0,
            state: STATE_LIVE,
        }
    }

    #[test]
    fn the_store_directory_and_every_file_in_it_are_private() {
        let dir = scratch("perm");
        let mut store = Store::open(&dir).unwrap();
        store.insert_prompt(&new_prompt(1, "hello world")).unwrap();
        store
            .append_actions(1, "cli", &[("assign".into(), serde_json::json!({}))])
            .unwrap();
        store.tighten_permissions().unwrap();
        assert_eq!(mode(&dir), 0o700);
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            assert_eq!(mode(&entry.path()), 0o600, "{:?}", entry.file_name());
            files += 1;
        }
        assert!(files >= 1);
        // an existing loose directory is tightened on open
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(store);
        let _ = Store::open(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prompts_insert_once_and_come_back_oldest_first() {
        let dir = scratch("insert");
        let mut store = Store::open(&dir).unwrap();
        assert!(store
            .insert_prompt(&new_prompt(20, "second one here"))
            .unwrap());
        assert!(store
            .insert_prompt(&new_prompt(10, "first one here"))
            .unwrap());
        assert!(
            !store
                .insert_prompt(&new_prompt(10, "first one here"))
                .unwrap(),
            "same id is ignored"
        );
        let rows = store.live_prompts().unwrap();
        assert_eq!(rows.iter().map(|r| r.ts).collect::<Vec<_>>(), [10, 20]);
        assert_eq!(rows[0].text, "first one here");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_owner_log_refuses_update_and_delete() {
        let dir = scratch("append-only");
        let mut store = Store::open(&dir).unwrap();
        let id = store
            .append_actions(
                5,
                "inbox",
                &[("assign".into(), serde_json::json!({"a": 1}))],
            )
            .unwrap()[0];
        let err = store
            .conn
            .execute("UPDATE owner_action SET kind = 'x' WHERE id = ?1", [id])
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");
        let err = store
            .conn
            .execute("DELETE FROM owner_action", [])
            .unwrap_err();
        assert!(err.to_string().contains("append-only"), "{err}");
        assert_eq!(store.actions().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn erasing_and_redacting_keep_offsets_and_remove_text_from_search() {
        let dir = scratch("erase");
        let mut store = Store::open(&dir).unwrap();
        let text = "ship the build. tell him dinner is at eight. ship it today";
        store.insert_prompt(&new_prompt(1, text)).unwrap();
        let id = PromptId::derive("mac", 1, text);
        assert_eq!(store.fts_search("\"din\"").unwrap().len(), 1);
        let s = text.find("tell").unwrap();
        let e = text.find("ship it").unwrap();
        assert!(store.redact_span(&id, Span::new(s, e)).unwrap());
        let row = store.prompt_by_id(&id).unwrap().unwrap();
        assert_eq!(row.text.len(), text.len(), "offsets stay valid");
        assert!(row.redacted);
        assert!(!row.text.contains("dinner"));
        assert!(row.text.starts_with("ship the build. "));
        assert!(row.text.ends_with("ship it today"));
        assert!(store.fts_search("\"din\"").unwrap().is_empty());
        assert_eq!(store.fts_search("\"bui\"").unwrap().len(), 1);
        assert!(
            !store.redact_span(&id, Span::new(0, 9999)).unwrap(),
            "out of range is refused"
        );

        assert!(store.erase_prompt(&id, STATE_FORGOTTEN).unwrap());
        assert!(store.live_prompts().unwrap().is_empty());
        assert!(store.fts_search("\"bui\"").unwrap().is_empty());
        assert!(
            !store.insert_prompt(&new_prompt(1, text)).unwrap(),
            "a forgotten prompt is not resurrected"
        );
        assert!(store.live_prompts().unwrap().is_empty());
        assert!(
            !store.erase_prompt(&id, STATE_FORGOTTEN).unwrap(),
            "already gone"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fts_finds_substrings() {
        let dir = scratch("fts");
        let mut store = Store::open(&dir).unwrap();
        store
            .insert_prompt(&new_prompt(1, "the harbor tide table export is broken"))
            .unwrap();
        store
            .insert_prompt(&new_prompt(2, "harbor harbor harbor tide"))
            .unwrap();
        store
            .insert_prompt(&new_prompt(3, "nothing relevant at all in this sentence"))
            .unwrap();
        let hits = store
            .fts_search("\"har\" OR \"arb\" OR \"rbo\" OR \"bor\"")
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert!(store.fts_search("\"zzz\"").unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn seals_are_insert_or_ignore_so_closed_bounds_never_move() {
        let dir = scratch("seal");
        let store = Store::open(&dir).unwrap();
        let s = Seal {
            project: "a".into(),
            seq: 1,
            start_ts: 10,
            end_ts: 20,
            sealed_at: 30,
        };
        assert!(store.insert_seal(&s).unwrap());
        let moved = Seal {
            end_ts: 99,
            ..s.clone()
        };
        assert!(!store.insert_seal(&moved).unwrap());
        assert_eq!(store.seals().unwrap(), vec![s]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_readonly_open_cannot_write_and_a_missing_store_is_none() {
        let dir = scratch("ro");
        assert!(Store::open_readonly(&dir).unwrap().is_none());
        {
            let mut store = Store::open(&dir).unwrap();
            store
                .insert_prompt(&new_prompt(1, "some words go here"))
                .unwrap();
        }
        let mut ro = Store::open_readonly(&dir).unwrap().unwrap();
        assert_eq!(ro.live_prompts().unwrap().len(), 1);
        assert!(ro
            .insert_prompt(&new_prompt(2, "another sentence goes here"))
            .is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn embeddings_cache_by_hash_and_model_fingerprint() {
        let dir = scratch("emb");
        let mut store = Store::open(&dir).unwrap();
        store
            .put_embeddings("m1", 2, &[([1; 16], vec![1, 2, 3, 4])])
            .unwrap();
        assert_eq!(store.cached_embeddings("m1").unwrap().len(), 1);
        assert!(
            store.cached_embeddings("m2").unwrap().is_empty(),
            "another model never reuses vectors"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
