//! Claude Code transcripts under `~/.claude/projects`.
//!
//! ```text
//! <project>/<session-id>.jsonl                         a top-level session
//! <project>/<session-id>/subagents/agent-<id>.jsonl    a subagent it ran
//! <project>/<session-id>/subagents/workflows/<run>/agent-<id>.jsonl
//! ```

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, SeqAccess, Visitor};

use super::{SessionInfo, Tokens, Writer, lines};

const PROVIDER: &str = "claude-code";

pub fn refresh(w: &mut Writer, home: &Path) -> Result<()> {
    for file in discover(&home.join(".claude/projects")) {
        read_file(w, &file)?;
    }
    Ok(())
}

struct File {
    path: PathBuf,
    id: String,
    parent: Option<String>,
}

fn discover(base: &Path) -> Vec<File> {
    let mut files = Vec::new();
    for project in dirs(base) {
        let Ok(entries) = std::fs::read_dir(&project) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(id) = jsonl_stem(&path) {
                    files.push(File { id: id.to_string(), path, parent: None });
                }
            } else if path.is_dir() {
                let root = key(&entry.file_name().to_string_lossy());
                subagents(&path.join("subagents"), &root, &mut files);
            }
        }
    }
    files
}

/// Subagent transcripts, including those a workflow ran, which sit one level
/// deeper in `subagents/workflows/<run>/`. All of them count toward the
/// top-level session.
fn subagents(dir: &Path, root: &str, files: &mut Vec<File>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subagents(&path, root, files);
        } else if let Some(stem) = jsonl_stem(&path) {
            let id = stem.strip_prefix("agent-").unwrap_or(stem).to_string();
            files.push(File { path, id, parent: Some(root.to_string()) });
        }
    }
}

fn dirs(base: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(base) else { return Vec::new() };
    entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

fn jsonl_stem(path: &Path) -> Option<&str> {
    (path.extension()? == "jsonl").then_some(())?;
    path.file_stem()?.to_str()
}

fn key(id: &str) -> String {
    format!("{PROVIDER}:{id}")
}

#[derive(Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    #[serde(default, deserialize_with = "blocks")]
    content: Vec<Block>,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
}

fn read_file(w: &mut Writer, f: &File) -> Result<()> {
    let Ok(meta) = std::fs::metadata(&f.path) else { return Ok(()) };
    let size = meta.len();
    let source = f.path.to_string_lossy();
    let Some(from) = w.resume_offset(&source, size)? else { return Ok(()) };

    let id = key(&f.id);
    let mut cwd: Option<String> = None;
    let mut model: Option<String> = None;
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;

    let end = lines::for_each(&f.path, from, |offset, line| {
        let Ok(r) = serde_json::from_str::<Record>(line) else { return Ok(()) };
        let Some(ts) = r.timestamp else { return Ok(()) };
        if cwd.is_none() {
            cwd = r.cwd;
        }
        let mut wrote_block = false;
        if let Some(m) = r.message {
            if let Some(name) = m.model.filter(|n| !n.starts_with('<')) {
                model = Some(name);
            }
            if let Some(u) = m.usage {
                // A response is repeated on one line per content block; the
                // message id keeps it to one row.
                let row = m.id.unwrap_or_else(|| format!("@{offset}"));
                let tokens = Tokens {
                    input: u.input_tokens.unwrap_or(0),
                    output: u.output_tokens.unwrap_or(0),
                    cache_read: u.cache_read_input_tokens.unwrap_or(0),
                    cache_write: u.cache_creation_input_tokens.unwrap_or(0),
                    reported_usd: None,
                };
                w.usage(&id, &row, &ts, model.as_deref(), tokens)?;
            }
            for (i, b) in m.content.iter().enumerate() {
                let kind = match b.kind.as_deref() {
                    Some("tool_use") if b.name.as_deref() == Some("Agent") => "subagent_spawn",
                    Some("tool_use") => "tool_call",
                    Some("tool_result") => "tool_result",
                    _ => continue,
                };
                w.event(&id, &ts, kind, b.name.as_deref(), &source, offset, i)?;
                wrote_block = true;
            }
        }
        if !wrote_block {
            let kind = match r.kind.as_deref() {
                Some("user") => Some("user_message"),
                Some("assistant") => Some("assistant_message"),
                _ => None,
            };
            if let Some(kind) = kind {
                w.event(&id, &ts, kind, None, &source, offset, 0)?;
            }
        }
        first.get_or_insert_with(|| ts.clone());
        last = Some(ts);
        Ok(())
    })?;

    if let (Some(first), Some(last)) = (&first, &last) {
        w.session(&SessionInfo {
            id: &id,
            provider: PROVIDER,
            cwd: cwd.as_deref().unwrap_or(""),
            model: model.as_deref(),
            parent: f.parent.as_deref(),
            source_file: &source,
            first_ts: first,
            last_ts: last,
        })?;
    }
    w.set_offset(&source, end, size)?;
    Ok(())
}

/// `content` is a plain string on typed prompts and a list of blocks
/// otherwise; only the blocks matter here.
fn blocks<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Block>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Vec<Block>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a string or a list of content blocks")
        }
        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<BlockOrOther>()? {
                if let BlockOrOther::Block(b) = item {
                    out.push(b);
                }
            }
            Ok(out)
        }
    }
    d.deserialize_any(V)
}

/// A list item that is not an object is skipped rather than failing the line.
enum BlockOrOther {
    Block(Block),
    Other,
}

impl<'de> Deserialize<'de> for BlockOrOther {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = BlockOrOther;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a content block")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind = None;
                let mut name = None;
                while let Some(k) = map.next_key::<std::borrow::Cow<str>>()? {
                    match k.as_ref() {
                        "type" => kind = map.next_value()?,
                        "name" => name = map.next_value()?,
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(BlockOrOther::Block(Block { kind, name }))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(BlockOrOther::Other)
            }
        }
        d.deserialize_any(V)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Indexer, open};
    use std::io::Write;

    #[test]
    fn reads_a_transcript_incrementally_and_counts_usage_once() {
        let home = std::env::temp_dir().join(format!("agent-tui-claude-{}", std::process::id()));
        let proj = home.join(".claude/projects/-tmp-repo");
        std::fs::create_dir_all(proj.join("s1/subagents")).unwrap();
        let usage = r#""usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":0}"#;
        let lines = [
            r#"{"type":"user","timestamp":"2026-11-30T10:00:00.000Z","cwd":"/tmp/repo","message":{"role":"user","content":"hej"}}"#.to_string(),
            format!(r#"{{"type":"assistant","timestamp":"2026-11-30T10:00:05.000Z","message":{{"id":"m1","model":"claude-opus-5-5","content":[{{"type":"text","text":"x"}}],{usage}}}}}"#),
            format!(r#"{{"type":"assistant","timestamp":"2026-11-30T10:00:06.000Z","message":{{"id":"m1","model":"claude-opus-5-5","content":[{{"type":"tool_use","name":"Bash","input":{{}}}}],{usage}}}}}"#),
        ];
        std::fs::write(proj.join("s1.jsonl"), format!("{}\n{}\n", lines[0], lines[1])).unwrap();
        std::fs::write(
            proj.join("s1/subagents/agent-a1.jsonl"),
            format!("{}\n", lines[0].replace("hej", "sub")),
        )
        .unwrap();

        let conn = open(&home.join("index.db")).unwrap();
        let mut ix = Indexer::with_home(home.clone()).unwrap();
        ix.refresh(&conn).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(proj.join("s1.jsonl"))
            .unwrap()
            .write_all(format!("{}\n", lines[2]).as_bytes())
            .unwrap();
        ix.refresh(&conn).unwrap();

        let q = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(q("SELECT COUNT(*) FROM events WHERE session_id = 'claude-code:s1'"), 3);
        assert_eq!(q("SELECT SUM(input_tokens + output_tokens + cache_read_tokens) FROM token_usage"), 115);
        assert_eq!(
            q("SELECT COUNT(*) FROM sessions WHERE id = 'claude-code:a1' AND parent_session_id = 'claude-code:s1'"),
            1
        );
        let usd: f64 = conn.query_row("SELECT usd FROM cost_estimates", [], |r| r.get(0)).unwrap();
        assert!((usd - (10.0 * 4.0 + 5.0 * 20.0 + 100.0 * 0.2) / 1e6).abs() < 1e-12);
        std::fs::remove_dir_all(home).unwrap();
    }
}
