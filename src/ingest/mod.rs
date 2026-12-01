//! agent-tui's own index of the agents' transcripts, so it runs on its own.
//!
//! Each provider reads its files incrementally from the byte offset it stopped
//! at last time and writes rows into the same tables the queries in `db` read.
//! Rows stay when an agent later deletes a transcript, so the index holds
//! history the files no longer do. Schema changes are therefore migrations
//! that keep the rows, never a rebuild.

mod claude;
mod codex;
mod copilot;
mod lines;
mod pi;
mod pricing;
mod project;
mod time;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

/// Bump with a new step in `migrate` whenever the schema changes.
const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
  id                TEXT PRIMARY KEY,
  provider          TEXT NOT NULL,
  cwd               TEXT NOT NULL,
  project           TEXT,
  model             TEXT,
  status            TEXT NOT NULL,
  started_at        TEXT NOT NULL,
  last_activity_at  TEXT,
  parent_session_id TEXT,
  source_file       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions (parent_session_id);
CREATE INDEX IF NOT EXISTS idx_sessions_source ON sessions (source_file);
CREATE TABLE IF NOT EXISTS events (
  session_id  TEXT NOT NULL,
  ts          TEXT NOT NULL,
  type        TEXT NOT NULL,
  tool_name   TEXT,
  source_file TEXT NOT NULL,
  byte_offset INTEGER NOT NULL,
  block_index INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (source_file, byte_offset, block_index, session_id)
);
CREATE INDEX IF NOT EXISTS idx_events_session ON events (session_id, ts);
CREATE INDEX IF NOT EXISTS idx_events_ts ON events (ts);
-- One row per model response. A provider that repeats a response's usage on
-- several lines writes the same key each time, so it is counted once.
CREATE TABLE IF NOT EXISTS token_usage (
  session_id         TEXT NOT NULL,
  key                TEXT NOT NULL,
  ts                 TEXT NOT NULL,
  model              TEXT,
  input_tokens       INTEGER NOT NULL DEFAULT 0,
  output_tokens      INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens  INTEGER NOT NULL DEFAULT 0,
  cache_write_tokens INTEGER NOT NULL DEFAULT 0,
  -- What the provider itself reports the response cost, where it does.
  reported_usd       REAL,
  PRIMARY KEY (session_id, key)
);
CREATE TABLE IF NOT EXISTS cost_estimates (
  session_id     TEXT NOT NULL,
  model          TEXT NOT NULL,
  usd            REAL NOT NULL,
  pricing_source TEXT NOT NULL,
  PRIMARY KEY (session_id, model)
);
CREATE TABLE IF NOT EXISTS files (
  source_file TEXT PRIMARY KEY,
  offset      INTEGER NOT NULL,
  size        INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
";

/// `~/.agent-tui/index.db`.
pub fn default_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    Path::new(&home).join(".agent-tui/index.db")
}

/// Opens the index, creating or migrating it.
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    migrate(&conn, version)?;
    conn.execute_batch(SCHEMA)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(conn)
}

/// Brings an index written by an older version up to `SCHEMA_VERSION`,
/// keeping its rows. Add a step for each new version; never drop a table.
fn migrate(conn: &Connection, from: i64) -> Result<()> {
    if from > SCHEMA_VERSION {
        anyhow::bail!("the index was written by a newer agent-tui (schema {from}); update agent-tui");
    }
    // Version 1 only ever existed before the first release.
    if from == 1 {
        // Re-reading Pi's files fills in its reported costs: rows are keyed,
        // so reading a file again rewrites them instead of adding more.
        conn.execute_batch(
            "ALTER TABLE token_usage ADD COLUMN reported_usd REAL;
             DELETE FROM files WHERE source_file IN (SELECT source_file FROM sessions WHERE provider = 'pi-cli');",
        )?;
    }
    Ok(())
}

/// Brings the index up to date with the transcripts on disk.
pub struct Indexer {
    home: PathBuf,
    projects: project::Resolver,
    prices: pricing::Table,
}

impl Indexer {
    /// Reads the transcripts under the user's home folder.
    pub fn new() -> Result<Self> {
        Self::with_home(PathBuf::from(std::env::var("HOME").unwrap_or_default()))
    }

    pub fn with_home(home: PathBuf) -> Result<Self> {
        let prices = pricing::Table::load(&home)?;
        Ok(Indexer { home, projects: project::Resolver::default(), prices })
    }

    /// Reads whatever was appended since the last call. Returns the number of
    /// sessions that changed.
    pub fn refresh(&mut self, conn: &Connection) -> Result<usize> {
        let tx = conn.unchecked_transaction()?;
        let mut w = Writer { tx: &tx, projects: &mut self.projects, touched: HashSet::new() };
        claude::refresh(&mut w, &self.home)?;
        codex::refresh(&mut w, &self.home)?;
        copilot::refresh(&mut w, &self.home)?;
        pi::refresh(&mut w, &self.home)?;
        let mut touched = std::mem::take(&mut w.touched);
        let priced: Option<String> =
            tx.query_row("SELECT value FROM meta WHERE key = 'prices'", [], |r| r.get(0)).optional()?;
        let changed = touched.len();
        if priced.as_deref() != Some(self.prices.version.as_str()) {
            // New prices: every estimate is recomputed, not just new sessions.
            let all = tx.prepare("SELECT DISTINCT session_id FROM token_usage")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()?;
            touched.extend(all);
            tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('prices', ?1)", [&self.prices.version])?;
        }
        pricing::update_costs(&tx, &self.prices, &touched)?;
        // A session counts as running while it wrote something in the last
        // five minutes, the same idle threshold agent-dashboard uses.
        tx.execute(
            "UPDATE sessions SET status = CASE
               WHEN last_activity_at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-5 minutes')
               THEN 'running' ELSE 'completed' END",
            [],
        )?;
        tx.commit()?;
        Ok(changed)
    }
}

/// What a provider knows about a session after reading part of its file.
pub(crate) struct SessionInfo<'a> {
    pub id: &'a str,
    pub provider: &'a str,
    pub cwd: &'a str,
    pub model: Option<&'a str>,
    pub parent: Option<&'a str>,
    pub source_file: &'a str,
    pub first_ts: &'a str,
    pub last_ts: &'a str,
}

/// Shared row writing for every provider, inside one transaction.
pub(crate) struct Writer<'a> {
    tx: &'a rusqlite::Transaction<'a>,
    projects: &'a mut project::Resolver,
    touched: HashSet<String>,
}

impl Writer<'_> {
    /// Where reading `file` should resume, or None when it is unchanged.
    /// A file that shrank was rewritten, so its rows are dropped and it is
    /// read again from the start.
    pub fn resume_offset(&mut self, file: &str, size: u64) -> Result<Option<u64>> {
        let stored: Option<(u64, u64)> = self
            .tx
            .query_row("SELECT offset, size FROM files WHERE source_file = ?1", [file], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
            })
            .optional()?;
        match stored {
            Some((_, old)) if old == size => Ok(None),
            Some((offset, _)) if size >= offset => Ok(Some(offset)),
            Some(_) => {
                self.forget(file)?;
                Ok(Some(0))
            }
            None => Ok(Some(0)),
        }
    }

    pub fn set_offset(&self, file: &str, offset: u64, size: u64) -> Result<()> {
        self.tx
            .prepare_cached("INSERT OR REPLACE INTO files (source_file, offset, size) VALUES (?1, ?2, ?3)")?
            .execute(params![file, offset as i64, size as i64])?;
        Ok(())
    }

    fn forget(&mut self, file: &str) -> Result<()> {
        let ids: Vec<String> = self
            .tx
            .prepare("SELECT id FROM sessions WHERE source_file = ?1")?
            .query_map([file], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in &ids {
            self.tx.execute("DELETE FROM token_usage WHERE session_id = ?1", [id])?;
            self.tx.execute("DELETE FROM cost_estimates WHERE session_id = ?1", [id])?;
            self.tx.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        }
        self.tx.execute("DELETE FROM events WHERE source_file = ?1", [file])?;
        self.tx.execute("DELETE FROM files WHERE source_file = ?1", [file])?;
        Ok(())
    }

    pub fn session(&mut self, s: &SessionInfo) -> Result<()> {
        let project = self.projects.resolve(s.cwd);
        self.tx
            .prepare_cached(
                "INSERT INTO sessions (id, provider, cwd, project, model, status, started_at,
                   last_activity_at, parent_session_id, source_file)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'completed', ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   cwd = CASE WHEN sessions.cwd = '' THEN excluded.cwd ELSE sessions.cwd END,
                   project = COALESCE(sessions.project, excluded.project),
                   model = COALESCE(excluded.model, sessions.model),
                   started_at = MIN(sessions.started_at, excluded.started_at),
                   last_activity_at = MAX(sessions.last_activity_at, excluded.last_activity_at)",
            )?
            .execute(params![
                s.id, s.provider, s.cwd, project, s.model, s.first_ts, s.last_ts, s.parent, s.source_file
            ])?;
        self.touched.insert(s.id.to_string());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // one column each, in table order
    pub fn event(
        &self,
        session: &str,
        ts: &str,
        kind: &str,
        tool: Option<&str>,
        file: &str,
        offset: u64,
        block: usize,
    ) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT OR IGNORE INTO events (session_id, ts, type, tool_name, source_file, byte_offset, block_index)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![session, ts, kind, tool, file, offset as i64, block as i64])?;
        Ok(())
    }

    /// The model an earlier read stored for `session`, for a provider that
    /// names the model once per turn rather than on every response.
    pub fn stored_model(&self, session: &str) -> Result<Option<String>> {
        Ok(self
            .tx
            .prepare_cached("SELECT model FROM sessions WHERE id = ?1")?
            .query_row([session], |r| r.get(0))
            .optional()?
            .flatten())
    }

    /// Whether `session` has a usage row whose key does not start with `prefix`.
    pub fn has_usage_besides(&self, session: &str, prefix: &str) -> Result<bool> {
        Ok(self
            .tx
            .prepare_cached(
                "SELECT 1 FROM token_usage WHERE session_id = ?1 AND substr(key, 1, length(?2)) <> ?2 LIMIT 1",
            )?
            .exists(params![session, prefix])?)
    }

    pub fn usage(&self, session: &str, key: &str, ts: &str, model: Option<&str>, t: Tokens) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT OR REPLACE INTO token_usage (session_id, key, ts, model, input_tokens,
                   output_tokens, cache_read_tokens, cache_write_tokens, reported_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![session, key, ts, model, t.input, t.output, t.cache_read, t.cache_write, t.reported_usd])?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Tokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    /// The provider's own cost for this response, believed over list prices.
    pub reported_usd: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_1_index_is_migrated_with_its_rows() {
        let dir = std::env::temp_dir().join(format!("agent-tui-test-{}", std::process::id()));
        let path = dir.join("index.db");
        std::fs::create_dir_all(&dir).unwrap();
        let old = Connection::open(&path).unwrap();
        old.execute_batch(&SCHEMA.replace("  reported_usd       REAL,\n", "")).unwrap();
        old.execute("INSERT INTO files VALUES ('a', 1, 1)", []).unwrap();
        old.pragma_update(None, "user_version", 1).unwrap();
        drop(old);
        let conn = open(&path).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        conn.execute("UPDATE token_usage SET reported_usd = 0", []).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

}
