//! Pi sessions under `~/.pi/agent/sessions`.
//!
//! ```text
//! <encoded-cwd>/<timestamp>_<session-id>.jsonl
//! ```
//!
//! Only this tree is read: `auth.json` next to it holds credentials.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;

use super::{SessionInfo, Tokens, Writer, lines, time};

const PROVIDER: &str = "pi-cli";

pub fn refresh(w: &mut Writer, home: &Path) -> Result<()> {
    for file in discover(&home.join(".pi/agent/sessions")) {
        read_file(w, &file)?;
    }
    Ok(())
}

fn discover(base: &Path) -> Vec<PathBuf> {
    let Ok(dirs) = std::fs::read_dir(base) else { return Vec::new() };
    let mut files = Vec::new();
    for dir in dirs.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        files.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_file() && session_id(p).is_some()));
    }
    files
}

/// `<timestamp>_<uuid>.jsonl`: the part after the last `_` is the session id.
fn session_id(path: &Path) -> Option<&str> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    Some(stem.rsplit_once('_').map_or(stem, |(_, id)| id))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    timestamp: Option<Stamp>,
    cwd: Option<String>,
    model_id: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    role: Option<String>,
    model: Option<String>,
    tool_name: Option<String>,
    is_error: Option<bool>,
    timestamp: Option<Stamp>,
    usage: Option<Usage>,
}

/// Records carry an RFC 3339 string, messages epoch milliseconds.
#[derive(Deserialize)]
#[serde(untagged)]
enum Stamp {
    Text(String),
    Millis(f64),
}

impl Stamp {
    fn iso(&self) -> Option<String> {
        match self {
            Stamp::Text(s) => time::iso(s),
            Stamp::Millis(ms) if ms.is_finite() => Some(time::from_millis(*ms as i64)),
            Stamp::Millis(_) => None,
        }
    }
}

/// Pi's own accounting, with input excluding cache reads and writes, and its
/// own cost per response (`usage.cost.total`): 0 for a local model.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    input: Option<i64>,
    output: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    cost: Option<Cost>,
}

#[derive(Deserialize)]
struct Cost {
    total: Option<f64>,
}

fn read_file(w: &mut Writer, path: &Path) -> Result<()> {
    let Ok(meta) = std::fs::metadata(path) else { return Ok(()) };
    let size = meta.len();
    let source = path.to_string_lossy();
    let Some(from) = w.resume_offset(&source, size)? else { return Ok(()) };
    let Some(sid) = session_id(path) else { return Ok(()) };

    let id = format!("{PROVIDER}:{sid}");
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;

    let end = lines::for_each(path, from, |offset, line| {
        let Ok(r) = serde_json::from_str::<Record>(line) else { return Ok(()) };
        let ts = r.timestamp.as_ref().or(r.message.as_ref().and_then(|m| m.timestamp.as_ref())).and_then(Stamp::iso);
        if cwd.is_none() {
            cwd = r.cwd;
        }
        if r.model_id.is_some() {
            model = r.model_id;
        }
        if let (Some("message"), Some(m), Some(ts)) = (r.kind.as_deref(), &r.message, &ts) {
            if m.model.is_some() {
                model.clone_from(&m.model);
            }
            let kind = match m.role.as_deref() {
                _ if m.is_error == Some(true) => "error",
                Some("toolResult" | "tool") => "tool_result",
                _ if m.tool_name.is_some() => "tool_call",
                Some("user") => "user_message",
                _ => "assistant_message",
            };
            w.event(&id, ts, kind, m.tool_name.as_deref(), &source, offset, 0)?;
            if let Some(u) = &m.usage {
                let row = r.id.clone().unwrap_or_else(|| format!("@{offset}"));
                let tokens = Tokens {
                    input: u.input.unwrap_or(0),
                    output: u.output.unwrap_or(0),
                    cache_read: u.cache_read.unwrap_or(0),
                    cache_write: u.cache_write.unwrap_or(0),
                    reported_usd: u.cost.as_ref().and_then(|c| c.total),
                };
                w.usage(&id, &row, ts, model.as_deref(), tokens)?;
            }
        }
        if let Some(ts) = ts {
            first.get_or_insert_with(|| ts.clone());
            last = Some(ts);
        }
        Ok(())
    })?;

    if let (Some(first), Some(last)) = (&first, &last) {
        w.session(&SessionInfo {
            id: &id,
            provider: PROVIDER,
            cwd: cwd.as_deref().unwrap_or(""),
            model: model.as_deref(),
            // Pi records no subagent runs of its own.
            parent: None,
            source_file: &source,
            first_ts: first,
            last_ts: last,
        })?;
    }
    w.set_offset(&source, end, size)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Indexer, open};

    #[test]
    fn reads_a_session_and_its_usage() {
        let home = std::env::temp_dir().join(format!("agent-tui-pi-{}", std::process::id()));
        let dir = home.join(".pi/agent/sessions/--tmp-repo--");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(home.join(".pi/agent/auth.json"), "not json, never read").unwrap();
        let lines = [
            r#"{"type":"session","version":3,"id":"p1","timestamp":"2026-11-30T10:00:00.000Z","cwd":"/tmp/repo"}"#,
            r#"{"type":"model_change","id":"a","timestamp":"2026-11-30T10:00:00.100Z","provider":"ollama","modelId":"gemma4:26b"}"#,
            r#"{"type":"message","id":"b","timestamp":"2026-11-30T10:00:01.000Z","message":{"role":"user","content":"hej","timestamp":1796032801000}}"#,
            r#"{"type":"message","id":"c","message":{"role":"assistant","content":[],"model":"gemma4:26b","usage":{"input":30,"output":4,"cacheRead":0,"cacheWrite":0,"cost":{"total":0}},"timestamp":1796032802000}}"#,
            r#"{"type":"message","id":"d","timestamp":"2026-11-30T10:00:03.000Z","message":{"role":"toolResult","toolName":"bash","isError":false,"content":"x"}}"#,
        ];
        std::fs::write(dir.join("2026-11-30T10-00-00-000Z_p1.jsonl"), lines.join("\n") + "\n").unwrap();

        let conn = open(&home.join("index.db")).unwrap();
        Indexer::with_home(home.clone()).unwrap().refresh(&conn).unwrap();

        let q = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(q("SELECT COUNT(*) FROM events WHERE session_id = 'pi-cli:p1'"), 3);
        assert_eq!(q("SELECT COUNT(*) FROM events WHERE type = 'tool_result' AND tool_name = 'bash'"), 1);
        // The assistant line has only the message's epoch-millisecond stamp.
        assert_eq!(
            q("SELECT COUNT(*) FROM token_usage WHERE session_id = 'pi-cli:p1' AND key = 'c'
               AND ts = '2026-11-30T10:00:02.000Z' AND input_tokens = 30 AND model = 'gemma4:26b'"),
            1
        );
        assert_eq!(
            q("SELECT COUNT(*) FROM sessions WHERE id = 'pi-cli:p1' AND cwd = '/tmp/repo' AND provider = 'pi-cli'
               AND started_at = '2026-11-30T10:00:00.000Z' AND last_activity_at = '2026-11-30T10:00:03.000Z'"),
            1
        );
        // A local model costs nothing, but its session's time still counts.
        assert_eq!(
            q("SELECT COUNT(*) FROM cost_estimates WHERE session_id = 'pi-cli:p1' AND usd = 0 AND pricing_source = 'reported'"),
            1
        );
        std::fs::remove_dir_all(home).unwrap();
    }
}
