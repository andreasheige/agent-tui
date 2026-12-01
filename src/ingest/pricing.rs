//! List prices per model, and the cost estimate each session gets from them.
//!
//! Prices come from `prices.json` in the repository, built into the binary and
//! kept current by `scripts/update_prices.py` (a scheduled GitHub Action opens
//! a pull request when models.dev changes). `~/.agent-tui/prices.json`, in the
//! same format, overrides single models, e.g. with contracted rates.
//!
//! A model with no price gets no estimate, which the views show as "–" rather
//! than a guessed number. A provider that reports its own cost per response
//! (Pi does; for a local model it is 0) is believed over the table.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Transaction, params};
use serde::Deserialize;

const BUILT_IN: &str = include_str!("../../prices.json");

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    updated: String,
    models: HashMap<String, Price>,
}

pub struct Table {
    prices: HashMap<String, Price>,
    /// Changes whenever any price does, so stored estimates are recomputed.
    pub version: String,
}

impl Table {
    /// The built-in prices, with `<home>/.agent-tui/prices.json` on top.
    pub fn load(home: &Path) -> Result<Table> {
        let built_in: File = serde_json::from_str(BUILT_IN).context("built-in prices.json")?;
        let mut table = Table { prices: built_in.models, version: built_in.updated };
        let path = home.join(".agent-tui/prices.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
            let local: File = serde_json::from_str(&text).with_context(|| format!("cannot read {}", path.display()))?;
            table.version = format!("{}+local:{:016x}", table.version, fnv(&text));
            table.prices.extend(local.models);
        }
        Ok(table)
    }

    /// Matches after dropping a date suffix (`-20251001`), a context tag
    /// (`[1m]`) or a platform version (`@default`), so `claude-opus-4` never
    /// swallows an unknown `claude-opus-4-9`. Copilot's `claude-opus-4.8` is
    /// the same model as `claude-opus-4-8`.
    pub fn price(&self, model: &str) -> Option<Price> {
        let base = model.split(['[', '@']).next().unwrap_or(model);
        let dashed;
        let base = if base.starts_with("claude-") {
            dashed = base.replace('.', "-");
            dashed.as_str()
        } else {
            base
        };
        let base = match base.rsplit_once('-') {
            Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head,
            _ => base,
        };
        self.prices.get(base).copied()
    }
}

fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf29ce484222325, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// Recomputes the estimate per model for each session in `sessions`.
pub fn update_costs(tx: &Transaction, table: &Table, sessions: &HashSet<String>) -> Result<()> {
    // Tokens from rows without a reported cost are priced from the table;
    // reported costs are added as they are.
    let mut totals = tx.prepare_cached(
        "SELECT model,
           TOTAL(CASE WHEN reported_usd IS NULL THEN input_tokens END),
           TOTAL(CASE WHEN reported_usd IS NULL THEN output_tokens END),
           TOTAL(CASE WHEN reported_usd IS NULL THEN cache_read_tokens END),
           TOTAL(CASE WHEN reported_usd IS NULL THEN cache_write_tokens END),
           COUNT(*) - COUNT(reported_usd), TOTAL(reported_usd), COUNT(reported_usd)
         FROM token_usage WHERE session_id = ?1 AND model IS NOT NULL GROUP BY model",
    )?;
    let mut clear = tx.prepare_cached("DELETE FROM cost_estimates WHERE session_id = ?1")?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO cost_estimates (session_id, model, usd, pricing_source) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for id in sessions {
        type Row = (String, f64, f64, f64, f64, i64, f64, i64);
        let rows: Vec<Row> = totals
            .query_map([id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        clear.execute([id])?;
        for (model, input, output, cache_read, cache_write, unreported, reported_usd, reported) in rows {
            let listed = table.price(&model);
            let (usd, source) = match (listed, unreported, reported) {
                (_, 0, _) => (reported_usd, "reported".to_string()),
                (Some(p), _, r) => {
                    let priced = (input * p.input + output * p.output + cache_read * p.cache_read
                        + cache_write * p.cache_write)
                        / 1_000_000.0;
                    let source = if r > 0 { format!("{}+reported", table.version) } else { table.version.clone() };
                    (priced + reported_usd, source)
                }
                // Some rows have no price and no reported cost: a partial sum
                // would read as the whole, so the model gets no estimate.
                (None, _, _) => continue,
            };
            insert.execute(params![id, model, usd, source])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_models_only() {
        let t = Table::load(Path::new("/nonexistent")).unwrap();
        assert_eq!(t.price("claude-opus-5-5").unwrap().input, 4.0);
        assert_eq!(t.price("claude-haiku-4-5-20251001").unwrap().input, 1.0);
        assert_eq!(t.price("claude-opus-4-8[1m]").unwrap().output, 25.0);
        assert_eq!(t.price("claude-opus-4.8").unwrap().input, 5.0);
        assert_eq!(t.price("claude-opus-4-9"), None);
        assert_eq!(t.price("<synthetic>"), None);
    }

    #[test]
    fn local_file_overrides_and_changes_the_version() {
        let home = std::env::temp_dir().join(format!("agent-tui-prices-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".agent-tui")).unwrap();
        std::fs::write(
            home.join(".agent-tui/prices.json"),
            r#"{"models":{"claude-opus-5-5":{"input":1,"output":2}}}"#,
        )
        .unwrap();
        let t = Table::load(&home).unwrap();
        let built_in = Table::load(Path::new("/nonexistent")).unwrap();
        assert_eq!(t.price("claude-opus-5-5").unwrap(), Price { input: 1.0, output: 2.0, cache_read: 0.0, cache_write: 0.0 });
        assert_ne!(t.version, built_in.version);
        std::fs::remove_dir_all(home).unwrap();
    }
}
