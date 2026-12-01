//! Copilot CLI sessions under `$COPILOT_HOME` (default `~/.copilot`).
//!
//! ```text
//! session-store.db                    SQLite: sessions and per-response usage
//! session-state/<id>/events.jsonl     the event log of one session
//! ```
//!
//! The store is the list of sessions and the source of token usage; the event
//! log only adds events. A subagent is not a session of its own there but an
//! `agent_id` on usage rows and an `agentId` on event lines, so it becomes a
//! child session `<id>#<agent>` of the session it ran in.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use super::{SessionInfo, Tokens, Writer, lines, time};

const PROVIDER: &str = "copilot-cli";

pub fn refresh(w: &mut Writer, home: &Path) -> Result<()> {
    let base = copilot_home(home);
    let db = base.join("session-store.db");
    if !db.is_file() {
        return Ok(());
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("cannot open {}", db.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(1))?;
    let store = db.to_string_lossy();

    let sessions = read_sessions(&conn)?;
    let mut seen: HashMap<String, Seen> = HashMap::new();

    for s in &sessions {
        let file = base.join("session-state").join(&s.id).join("events.jsonl");
        read_events(w, &file, &s.id, &mut seen)?;
    }
    let fresh = read_usage(w, &conn, &store, &mut seen)?;

    // A session with no usage at all spans its own row, as agent-dashboard
    // has it. Only needed when the list of sessions changed.
    let listed = format!("{store}#sessions");
    let count = sessions.len() as u64;
    if fresh || w.resume_offset(&listed, count)?.is_some() {
        let with_usage: HashSet<String> = conn
            .prepare("SELECT DISTINCT session_id FROM assistant_usage_events")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for s in sessions.iter().filter(|s| !with_usage.contains(&s.id)) {
            let (Some(created), Some(updated)) = (&s.created, &s.updated) else { continue };
            let (_, e) = seen_mut(&mut seen, &s.id, None);
            e.span(created);
            e.span(updated);
        }
        w.set_offset(&listed, count, count)?;
    }

    let cwds: HashMap<&str, &str> = sessions.iter().map(|s| (s.id.as_str(), s.cwd.as_str())).collect();
    for (id, s) in &seen {
        let (Some(first), Some(last)) = (&s.first, &s.last) else { continue };
        w.session(&SessionInfo {
            id,
            provider: PROVIDER,
            cwd: cwds.get(s.session.as_str()).copied().unwrap_or(""),
            model: s.model.as_deref(),
            parent: s.parent.as_deref(),
            source_file: &store,
            first_ts: first,
            last_ts: last,
        })?;
    }
    Ok(())
}

/// Copilot honours `COPILOT_HOME`, so this does too — but only for the
/// user's own home, so an indexer pointed at another folder reads that one.
fn copilot_home(home: &Path) -> PathBuf {
    let own_home = std::env::var_os("HOME").is_some_and(|h| Path::new(&h) == home);
    match std::env::var_os("COPILOT_HOME") {
        Some(dir) if own_home && !dir.is_empty() => PathBuf::from(dir),
        _ => home.join(".copilot"),
    }
}

/// `copilot-cli:<id>`, or `copilot-cli:<id>#<agent>` for a subagent.
fn key(session: &str, agent: Option<&str>) -> String {
    match agent {
        Some(a) => format!("{PROVIDER}:{session}#{a}"),
        None => format!("{PROVIDER}:{session}"),
    }
}

/// What this refresh learned about one (possibly derived) session.
struct Seen {
    session: String,
    parent: Option<String>,
    model: Option<String>,
    first: Option<String>,
    last: Option<String>,
}

impl Seen {
    fn new(session: &str, agent: Option<&str>) -> Self {
        Seen {
            session: session.to_string(),
            parent: agent.map(|_| key(session, None)),
            model: None,
            first: None,
            last: None,
        }
    }

    fn span(&mut self, ts: &str) {
        if self.first.as_deref().is_none_or(|f| ts < f) {
            self.first = Some(ts.to_string());
        }
        if self.last.as_deref().is_none_or(|l| ts > l) {
            self.last = Some(ts.to_string());
        }
    }
}

fn seen_mut<'a>(map: &'a mut HashMap<String, Seen>, session: &str, agent: Option<&str>) -> (String, &'a mut Seen) {
    let id = key(session, agent);
    let entry = map.entry(id.clone()).or_insert_with(|| Seen::new(session, agent));
    (id, entry)
}

struct StoreSession {
    id: String,
    cwd: String,
    created: Option<String>,
    updated: Option<String>,
}

fn read_sessions(conn: &Connection) -> Result<Vec<StoreSession>> {
    let mut stmt = conn.prepare("SELECT id, cwd, created_at, updated_at FROM sessions")?;
    let rows = stmt.query_map([], |r| {
        Ok(StoreSession {
            id: r.get(0)?,
            cwd: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            created: r.get::<_, Option<String>>(2)?.as_deref().and_then(time::iso),
            updated: r.get::<_, Option<String>>(3)?.as_deref().and_then(time::iso),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    agent_id: Option<String>,
    data: Option<Data>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    tool_name: Option<String>,
}

fn read_events(w: &mut Writer, path: &Path, session: &str, map: &mut HashMap<String, Seen>) -> Result<()> {
    let Ok(meta) = std::fs::metadata(path) else { return Ok(()) };
    let size = meta.len();
    let source = path.to_string_lossy();
    let Some(from) = w.resume_offset(&source, size)? else { return Ok(()) };

    let end = lines::for_each(path, from, |offset, line| {
        let Ok(l) = serde_json::from_str::<Line>(line) else { return Ok(()) };
        let kind = match l.kind.as_deref() {
            Some("user.message") => "user_message",
            Some("assistant.message") => "assistant_message",
            Some("tool.execution_start") => "tool_call",
            Some("tool.execution_complete") => "tool_result",
            _ => return Ok(()),
        };
        let Some(ts) = l.timestamp.as_deref().and_then(time::iso) else { return Ok(()) };
        let tool = l.data.and_then(|d| d.tool_name);
        let (id, s) = seen_mut(map, session, l.agent_id.as_deref());
        s.span(&ts);
        w.event(&id, &ts, kind, tool.as_deref(), &source, offset, 0)
    })?;
    w.set_offset(&source, end, size)?;
    Ok(())
}

/// Usage rows added since the last read, by their autoincrement id. Returns
/// whether the store was read from the start.
fn read_usage(w: &mut Writer, conn: &Connection, store: &str, map: &mut HashMap<String, Seen>) -> Result<bool> {
    let max: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM assistant_usage_events", [], |r| r.get(0))?;
    let Some(from) = w.resume_offset(store, max as u64)? else { return Ok(false) };
    let mut stmt = conn.prepare(
        "SELECT id, session_id, agent_id, model, input_tokens, output_tokens, cache_read_tokens,
                cache_write_tokens, created_at
         FROM assistant_usage_events WHERE id > ?1 ORDER BY id",
    )?;
    let mut rows = stmt.query([from as i64])?;
    while let Some(r) = rows.next()? {
        let row: i64 = r.get(0)?;
        let session: String = r.get(1)?;
        let agent: Option<String> = r.get(2)?;
        let model: Option<String> = r.get(3)?;
        let Some(ts) = r.get::<_, Option<String>>(8)?.as_deref().and_then(time::iso) else { continue };
        let n = |i: usize| -> rusqlite::Result<i64> { Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0).max(0)) };
        // `input_tokens` includes cache reads and writes; the index keeps
        // them apart, as Claude reports them.
        let (cache_read, cache_write) = (n(6)?, n(7)?);
        let tokens = Tokens { input: (n(4)? - cache_read - cache_write).max(0), output: n(5)?, cache_read, cache_write, reported_usd: None };
        let (id, s) = seen_mut(map, &session, agent.as_deref());
        s.span(&ts);
        if model.is_some() {
            s.model.clone_from(&model);
        }
        w.usage(&id, &row.to_string(), &ts, model.as_deref(), tokens)?;
    }
    w.set_offset(store, max as u64, max as u64)?;
    Ok(from == 0)
}

#[cfg(test)]
mod tests {
    use super::super::{Indexer, open};
    use rusqlite::Connection;
    use std::io::Write;

    #[test]
    fn reads_the_store_read_only_and_splits_subagents() {
        let home = std::env::temp_dir().join(format!("agent-tui-copilot-{}", std::process::id()));
        let base = home.join(".copilot");
        let state = base.join("session-state/s1");
        std::fs::create_dir_all(&state).unwrap();
        let store = Connection::open(base.join("session-store.db")).unwrap();
        store
            .execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, created_at TEXT, updated_at TEXT);
                 CREATE TABLE assistant_usage_events (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT,
                   agent_id TEXT, model TEXT, input_tokens INTEGER, output_tokens INTEGER,
                   cache_read_tokens INTEGER, cache_write_tokens INTEGER, created_at TEXT);
                 INSERT INTO sessions VALUES
                   ('s1', '/tmp/repo', '2026-11-30T09:59:00.000Z', '2026-11-30T10:05:00.000Z'),
                   ('s2', '/tmp/other', '2026-11-30 08:00:00', '2026-11-30 08:01:00');
                 INSERT INTO assistant_usage_events (session_id, agent_id, model, input_tokens, output_tokens,
                   cache_read_tokens, cache_write_tokens, created_at) VALUES
                   ('s1', NULL, 'claude-opus-4.8', 1100, 10, 1000, 0, '2026-11-30T10:00:01.000Z'),
                   ('s1', 'a1', 'gpt-6.1-sol', 300, 5, 200, 0, '2026-11-30T10:00:03.000Z');",
            )
            .unwrap();
        let lines = [
            r#"{"type":"session.start","timestamp":"2026-11-30T09:59:00.000Z","data":{}}"#,
            r#"{"type":"user.message","timestamp":"2026-11-30T10:00:00.000Z","data":{"content":"hej"}}"#,
            r#"{"type":"tool.execution_start","timestamp":"2026-11-30T10:00:02.000Z","agentId":"a1","data":{"toolName":"bash"}}"#,
        ];
        std::fs::write(state.join("events.jsonl"), lines.join("\n") + "\n").unwrap();

        let conn = open(&home.join("index.db")).unwrap();
        let mut ix = Indexer::with_home(home.clone()).unwrap();
        ix.refresh(&conn).unwrap();
        store
            .execute(
                "INSERT INTO assistant_usage_events (session_id, agent_id, model, input_tokens, output_tokens,
                   cache_read_tokens, cache_write_tokens, created_at)
                 VALUES ('s1', NULL, 'claude-opus-4.8', 100, 1, 0, 0, '2026-11-30T10:00:09.000Z')",
                [],
            )
            .unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(state.join("events.jsonl"))
            .unwrap()
            .write_all(b"{\"type\":\"assistant.message\",\"timestamp\":\"2026-11-30T10:00:10.000Z\",\"data\":{}}\n")
            .unwrap();
        ix.refresh(&conn).unwrap();

        let q = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(q("SELECT COUNT(*) FROM events WHERE session_id = 'copilot-cli:s1'"), 2);
        assert_eq!(q("SELECT COUNT(*) FROM events WHERE session_id = 'copilot-cli:s1#a1' AND tool_name = 'bash'"), 1);
        assert_eq!(
            q("SELECT SUM(input_tokens)*10000 + SUM(cache_read_tokens) FROM token_usage WHERE session_id = 'copilot-cli:s1'"),
            200 * 10000 + 1000
        );
        assert_eq!(
            q("SELECT COUNT(*) FROM sessions WHERE id = 'copilot-cli:s1#a1' AND parent_session_id = 'copilot-cli:s1'
               AND cwd = '/tmp/repo' AND started_at = '2026-11-30T10:00:02.000Z'"),
            1
        );
        assert_eq!(
            q("SELECT COUNT(*) FROM sessions WHERE id = 'copilot-cli:s1' AND started_at = '2026-11-30T10:00:00.000Z'
               AND last_activity_at = '2026-11-30T10:00:10.000Z' AND model = 'claude-opus-4.8'"),
            1
        );
        // No usage: the session's own row gives its span.
        assert_eq!(
            q("SELECT COUNT(*) FROM sessions WHERE id = 'copilot-cli:s2' AND started_at = '2026-11-30T08:00:00.000Z'"),
            1
        );
        let usd: f64 = conn
            .query_row("SELECT usd FROM cost_estimates WHERE session_id = 'copilot-cli:s1'", [], |r| r.get(0))
            .unwrap();
        assert!((usd - (200.0 * 5.0 + 1000.0 * 0.5 + 11.0 * 25.0) / 1e6).abs() < 1e-12);
        drop(store);
        std::fs::remove_dir_all(home).unwrap();
    }
}
