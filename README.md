# agent-tui

A terminal dashboard for AI coding-agent sessions: Claude Code, Codex CLI,
GitHub Copilot CLI and Pi. See where your agent hours and token spend go, per
hour, per project and per day, without leaving the terminal.

It reads the agents' own transcript files on your machine. Nothing is sent
anywhere.

## Views

| Key | View | What it shows |
|---|---|---|
| `1` | **Hours** | Every session split at clock-hour boundaries, however long it ran: active minutes, events, tokens and estimated cost per hour. |
| `2` | **Sessions** | Top-level sessions with their subagents folded in, each with its title. |
| `3` | **Summary** | A bar chart and table per day, week, month, quarter or year, with a per-project or per-folder breakdown of the selected period. `Enter` on a day opens the **day view**: how many agents ran at once in each hour, and wall-clock time against summed agent time. |
| `4` | **Projects** | Projects side by side over today, 7 days, 30 days or all time: active time and cost as bars, cost per active hour, share of total cost. |

Agents are colour-coded (Claude orange, Copilot purple, Codex green, Pi blue).
Session titles come from each agent's own files: Claude Code's AI or custom
title, Codex's thread name, Copilot's session summary. A session with no title,
such as a `claude -p` script run, shows its first prompt instead, dimmed.

### Keys

| Key | Action |
|---|---|
| `1`–`4`, `v` | Switch view |
| `↑`/`↓`, `j`/`k` | Move the selection |
| `g` | Group by none, project or folder |
| `p` | Summary: next period. Projects: next range |
| `m` | Metric to chart or sort by: active time, cost or tokens |
| `a` | Active sessions only (Hours, Sessions) |
| `Enter`, `Esc` | Open or leave the day view |
| `r` | Reload now (it also reloads every 2 seconds) |
| `q` | Quit |

## How the numbers are counted

- **Active time** is the number of minutes with at least one event, summed
  per session. Three agents running in the same minute count as three
  minutes. The day view also shows **wall-clock time**, where that minute
  counts once.
- **Concurrent agents** in the day view counts agents with an event in the
  same 5-minute slot, so a short pause between tool calls does not count as
  stopped.
- **Cost** is an estimate at API list prices from `prices.json`, which a
  weekly job refreshes from [models.dev](https://models.dev). A model missing
  from it shows "–" instead of a guess. To use your own rates, put the models
  you want to change in `~/.agent-tui/prices.json`, in the same format; every
  estimate is recomputed when a price changes. Where an agent reports its own
  cost, that is used instead, so a local model through Pi costs $0 while its
  time still counts. With a Pro, Max or Team subscription you pay a flat fee,
  so the figure shows how much of it you use, not what you are billed.
- **Tokens** are counted once per model response. Claude Code repeats a
  response's usage on one line per content block, so counting lines would
  roughly double the total.
- Each hour gets the share of a session's cost that matches its share of the
  session's tokens. Totals are exact; the split per hour is approximate.

## Data source

On start, agent-tui reads the transcripts each agent writes and keeps an index
in `~/.agent-tui/index.db`. The first run reads everything, which takes a few
seconds; after that it reads only what was appended, every 2 seconds, so the
views stay live.

| Agent | Files read |
|---|---|
| Claude Code | `~/.claude/projects/` |
| Codex CLI | `~/.codex/sessions/` |
| GitHub Copilot CLI | `~/.copilot/` (or `$COPILOT_HOME`) |
| Pi | `~/.pi/agent/sessions/` |

Rows stay in the index when an agent later deletes an old transcript (Claude
Code removes them after a set number of days), so history builds up from the
first run on. Deleting the index rebuilds it from what is on disk, which loses
the history of transcripts that are gone.

Set `AGENT_TUI_DB` to read an existing agent-dashboard database instead. It is
opened read-only.

## Install

Requires Rust 1.89 or newer.

```sh
cargo install --git https://github.com/andreasheige/agent-tui
agent-tui
```

From a clone:

```sh
git clone https://github.com/andreasheige/agent-tui
cd agent-tui
cargo install --path .
agent-tui
```

## Development

```sh
cargo test
cargo clippy --all-targets
```

## License

[MIT](LICENSE)
