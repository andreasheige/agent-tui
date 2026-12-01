//! Codex rollouts under `~/.codex/sessions`.
//!
//! ```text
//! YYYY/MM/DD/rollout-<timestamp>-<thread-id>.jsonl   one thread, top-level or subagent
//! ```
//!
//! Every line is an envelope `{timestamp, ordinal, type, payload}`. The first
//! `session_meta` names the thread, its cwd and, for a subagent or a fork, its
//! parent. A subagent's file starts with a replay of the parent's history,
//! up to `subagent_history_start_ordinal`; those lines are the parent's.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;

use super::{SessionInfo, Tokens, Writer, lines, time};

const PROVIDER: &str = "codex-cli";

pub fn refresh(w: &mut Writer, home: &Path) -> Result<()> {
    let mut files = Vec::new();
    walk(&home.join(".codex/sessions"), 3, &mut files);
    for file in files {
        read_file(w, &file)?;
    }
    Ok(())
}

/// Rollouts are nested by date, three levels deep.
fn walk(dir: &Path, depth: u32, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                walk(&path, depth - 1, files);
            }
        } else if thread_id(&path).is_some() {
            files.push(path);
        }
    }
}

/// `rollout-<timestamp>-<uuid>.jsonl`: the trailing uuid is the thread's id,
/// the same one its `session_meta` carries.
fn thread_id(path: &Path) -> Option<&str> {
    let stem = path.file_name()?.to_str()?.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let uuid = stem.get(stem.len().checked_sub(36)?..)?;
    let is_uuid = uuid.bytes().enumerate().all(|(i, b)| match i {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    });
    Some(if is_uuid { uuid } else { stem })
}

fn key(id: &str) -> String {
    format!("{PROVIDER}:{id}")
}

#[derive(Deserialize)]
struct Envelope {
    timestamp: Option<String>,
    ordinal: Option<i64>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<Payload>,
}

/// The fields any payload type uses; each type fills its own.
#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    // session_meta
    cwd: Option<String>,
    parent_thread_id: Option<String>,
    forked_from_id: Option<String>,
    subagent_history_start_ordinal: Option<i64>,
    // turn_context
    model: Option<String>,
    // token_usage_record
    response_id: Option<String>,
    usage: Option<Usage>,
    // event_msg / token_count
    info: Option<TokenCount>,
    // response_item
    role: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct TokenCount {
    total_token_usage: Option<Usage>,
    last_token_usage: Option<Usage>,
}

/// OpenAI's usage: `input_tokens` includes the cached part.
#[derive(Deserialize)]
struct Usage {
    input_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    cache_write_input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    total_tokens: Option<i64>,
}

impl Usage {
    /// In the index's terms, where input excludes cache reads and writes as
    /// it does for Claude. Output already includes reasoning tokens.
    fn tokens(&self) -> Tokens {
        let cache_read = self.cached_input_tokens.unwrap_or(0);
        let cache_write = self.cache_write_input_tokens.unwrap_or(0);
        Tokens {
            input: (self.input_tokens.unwrap_or(0) - cache_read - cache_write).max(0),
            output: self.output_tokens.unwrap_or(0),
            cache_read,
            cache_write,
            reported_usd: None,
        }
    }
}

fn read_file(w: &mut Writer, path: &Path) -> Result<()> {
    let Ok(meta) = std::fs::metadata(path) else { return Ok(()) };
    let size = meta.len();
    let source = path.to_string_lossy();
    let Some(from) = w.resume_offset(&source, size)? else { return Ok(()) };
    let Some(thread) = thread_id(path) else { return Ok(()) };

    let id = key(thread);
    // The model is named once per turn, so a later read starts from the
    // one stored before.
    let mut model = if from > 0 { w.stored_model(&id)? } else { None };
    let mut cwd: Option<String> = None;
    let mut parent: Option<String> = None;
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;
    let mut meta_seen = from > 0;
    let mut history_end = 0;
    let mut saw_record = false;
    let mut counts: Vec<(String, String, Tokens)> = Vec::new();

    let end = lines::for_each(path, from, |offset, line| {
        let Ok(e) = serde_json::from_str::<Envelope>(line) else { return Ok(()) };
        let Some(p) = e.payload else { return Ok(()) };
        // A subagent's replay of its parent's history: counting it would
        // duplicate the parent's events and usage.
        if e.ordinal.unwrap_or(0) < history_end {
            return Ok(());
        }
        let ts = e.timestamp.as_deref().and_then(time::iso);
        match e.kind.as_deref() {
            Some("session_meta") if !meta_seen => {
                // Only the first one describes this file; a later one comes
                // with the replayed history.
                meta_seen = true;
                history_end = p.subagent_history_start_ordinal.unwrap_or(0);
                cwd = p.cwd;
                parent = p.parent_thread_id.or(p.forked_from_id).map(|p| key(&p)).filter(|p| *p != id);
            }
            Some("turn_context") => {
                if p.model.is_some() {
                    model = p.model;
                }
                if cwd.is_none() {
                    cwd = p.cwd;
                }
            }
            Some("token_usage_record") => {
                // One record per model response, with that response's own usage.
                saw_record = true;
                if let (Some(ts), Some(u)) = (&ts, &p.usage) {
                    let row = p.response_id.unwrap_or_else(|| format!("@{offset}"));
                    w.usage(&id, &row, ts, model.as_deref(), u.tokens())?;
                }
            }
            Some("event_msg") if p.kind.as_deref() == Some("token_count") => {
                // Older rollouts have only these. `last_token_usage` is the
                // response's own usage; the running total keys it, so the
                // same report written twice counts once.
                if let (Some(ts), Some(info)) = (&ts, &p.info)
                    && let (Some(total), Some(u)) = (&info.total_token_usage, &info.last_token_usage)
                {
                    counts.push((format!("tc:{}", total.total_tokens.unwrap_or(0)), ts.clone(), u.tokens()));
                }
            }
            Some("response_item") => {
                if let Some(ts) = &ts {
                    let kind = match p.kind.as_deref() {
                        Some("message") if p.role.as_deref() == Some("assistant") => "assistant_message",
                        Some("message") => "user_message",
                        Some("agent_message") => "assistant_message",
                        Some("function_call" | "custom_tool_call") if p.name.as_deref() == Some("spawn_agent") => {
                            "subagent_spawn"
                        }
                        Some("function_call" | "custom_tool_call") => "tool_call",
                        Some("function_call_output" | "custom_tool_call_output") => "tool_result",
                        _ => "",
                    };
                    if !kind.is_empty() {
                        w.event(&id, ts, kind, p.name.as_deref(), &source, offset, 0)?;
                    }
                }
            }
            _ => {}
        }
        if let Some(ts) = ts {
            first.get_or_insert_with(|| ts.clone());
            last = Some(ts);
        }
        Ok(())
    })?;

    // Newer rollouts write a token_usage_record before each token_count for
    // the same response, and the two drift apart after a compaction, so the
    // counts stand in only for a file that has no records at all.
    if !saw_record && !counts.is_empty() && !(from > 0 && w.has_usage_besides(&id, "tc:")?) {
        for (row, ts, tokens) in &counts {
            w.usage(&id, row, ts, model.as_deref(), *tokens)?;
        }
    }

    if let (Some(first), Some(last)) = (&first, &last) {
        w.session(&SessionInfo {
            id: &id,
            provider: PROVIDER,
            cwd: cwd.as_deref().unwrap_or(""),
            model: model.as_deref(),
            parent: parent.as_deref(),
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
    use std::io::Write;

    const PARENT: &str = "01a20d29-c898-7a01-a22b-c6a144421ddb";
    const CHILD: &str = "01a20d29-0000-7a01-a22b-c6a144421ddb";

    fn usage(input: i64, cached: i64, output: i64) -> String {
        format!(
            r#"{{"input_tokens":{input},"cached_input_tokens":{cached},"cache_write_input_tokens":0,"output_tokens":{output},"total_tokens":{}}}"#,
            input + output
        )
    }

    #[test]
    fn reads_records_skips_replayed_history_and_falls_back_to_token_counts() {
        let home = std::env::temp_dir().join(format!("agent-tui-codex-{}", std::process::id()));
        let day = home.join(".codex/sessions/2026/11/30");
        std::fs::create_dir_all(&day).unwrap();
        let line = |ts: &str, ord: i64, kind: &str, payload: String| {
            format!(r#"{{"timestamp":"2026-11-30T10:00:{ts}.000Z","ordinal":{ord},"type":"{kind}","payload":{payload}}}"#)
        };
        let record = |resp: &str, u: String| format!(r#"{{"response_id":"{resp}","usage":{u}}}"#);
        let count = |total: String, last: String| {
            format!(r#"{{"type":"token_count","info":{{"total_token_usage":{total},"last_token_usage":{last}}}}}"#)
        };
        let parent = [
            line("00", 0, "session_meta", format!(r#"{{"id":"{PARENT}","cwd":"/tmp/repo"}}"#)),
            line("01", 1, "turn_context", r#"{"model":"gpt-6.1-sol","cwd":"/tmp/repo"}"#.into()),
            line("02", 2, "response_item", r#"{"type":"message","role":"user","content":[]}"#.into()),
            line("03", 3, "token_usage_record", record("r1", usage(1000, 800, 50))),
            line("04", 4, "event_msg", count(usage(1000, 800, 50), usage(1000, 800, 50))),
            line("05", 5, "response_item", r#"{"type":"function_call","name":"spawn_agent","arguments":"{}"}"#.into()),
        ];
        let appended = [
            line("06", 6, "token_usage_record", record("r2", usage(2000, 1000, 10))),
            line("07", 7, "event_msg", count(usage(3000, 1800, 60), usage(2000, 1000, 10))),
        ];
        // A subagent from before token_usage_record existed: its replay of the
        // parent (ordinals 0-1) is skipped, and a token_count repeated with
        // the same running total counts once.
        let child = [
            line(
                "10",
                0,
                "session_meta",
                format!(
                    r#"{{"id":"{CHILD}","cwd":"/tmp/repo","parent_thread_id":"{PARENT}","subagent_history_start_ordinal":2}}"#
                ),
            ),
            line("10", 1, "event_msg", count(usage(1000, 800, 50), usage(1000, 800, 50))),
            line("11", 2, "turn_context", r#"{"model":"gpt-6.1-sol"}"#.into()),
            line("12", 3, "event_msg", count(usage(500, 0, 5), usage(500, 0, 5))),
            line("12", 4, "event_msg", count(usage(500, 0, 5), usage(500, 0, 5))),
        ];
        let pfile = day.join(format!("rollout-2026-11-30T10-00-00-{PARENT}.jsonl"));
        std::fs::write(&pfile, parent.join("\n") + "\n").unwrap();
        std::fs::write(day.join(format!("rollout-2026-11-30T10-00-10-{CHILD}.jsonl")), child.join("\n") + "\n")
            .unwrap();

        let conn = open(&home.join("index.db")).unwrap();
        let mut ix = Indexer::with_home(home.clone()).unwrap();
        ix.refresh(&conn).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&pfile)
            .unwrap()
            .write_all((appended.join("\n") + "\n").as_bytes())
            .unwrap();
        ix.refresh(&conn).unwrap();

        let q = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        let p = format!("codex-cli:{PARENT}");
        let c = format!("codex-cli:{CHILD}");
        assert_eq!(q(&format!("SELECT COUNT(*) FROM events WHERE session_id = '{p}'")), 2);
        assert_eq!(q(&format!("SELECT COUNT(*) FROM events WHERE session_id = '{p}' AND type = 'subagent_spawn'")), 1);
        // r1: 200 + 800 cached + 50; r2: 1000 + 1000 cached + 10. The second
        // read keeps the stored model and ignores the token_count echoes.
        assert_eq!(
            q(&format!(
                "SELECT SUM(input_tokens)*1000000 + SUM(cache_read_tokens)*100 + SUM(output_tokens) FROM token_usage
                 WHERE session_id = '{p}' AND model = 'gpt-6.1-sol'"
            )),
            1_200 * 1_000_000 + 1_800 * 100 + 60
        );
        assert_eq!(q(&format!("SELECT SUM(input_tokens + output_tokens) FROM token_usage WHERE session_id = '{c}'")), 505);
        assert_eq!(
            q(&format!(
                "SELECT COUNT(*) FROM sessions WHERE id = '{c}' AND parent_session_id = '{p}'
                 AND started_at = '2026-11-30T10:00:10.000Z' AND cwd = '/tmp/repo'"
            )),
            1
        );
        let usd: f64 =
            conn.query_row(&format!("SELECT usd FROM cost_estimates WHERE session_id = '{p}'"), [], |r| r.get(0)).unwrap();
        assert!((usd - (1_200.0 * 2.0 + 1_800.0 * 0.1 + 60.0 * 10.0) / 1e6).abs() < 1e-12);
        std::fs::remove_dir_all(home).unwrap();
    }
}
