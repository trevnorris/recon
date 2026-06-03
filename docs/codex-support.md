# Codex support (fork notes)

This fork of [gavraz/recon](https://github.com/gavraz/recon) adds **OpenAI Codex
CLI** sessions to Recon's dashboard alongside Claude Code. It is **additive**:
all upstream Claude logic is untouched, so the branch stays easy to review and to
rebase on upstream.

- Branch: `codex-support`
- Status: **Step 1 complete and validated end-to-end** (discovery + parse +
  file-based status). **Step 2 pending** (TUI scraping to catch mid-task
  approval prompts — see [Pending: step 2](#pending-step-2)).

## What it does

`recon` (and `recon json`, `recon view`) now lists Claude **and** Codex sessions
in one view:

- A color-coded **Agent** column (`claude` / `codex`) in the table.
- An `"agent"` field in `recon json`.
- Per-Codex-session: model, real context-window %, token usage, last activity,
  and status (New / Working / Input / Idle) — including **"awaiting input"**,
  the signal that matters most when juggling agents.

Nothing about Claude detection changed.

## Design

The Claude/Codex split lives almost entirely in `src/session.rs`. The data model
and UI are agent-agnostic.

### Data-model changes (`src/session.rs`)

```rust
pub enum AgentKind { Claude, Codex }   // on Session.agent_kind

struct Session {
    // ...
    pub agent_kind: AgentKind,
    pub context_window: Option<u64>,   // explicit window (Codex reads it from the
                                       // rollout); None => model::context_window()
}
```

`Session::effective_window()` prefers `context_window` when set, else falls back
to the model-name lookup. `token_display`/`token_ratio` use it.

### Discovery pipeline (Codex)

`discover_sessions()` runs the existing Claude scan, then appends
`discover_codex_sessions()`. For each live `codex` tmux pane it links the pane to
its rollout file and parses it.

1. **`discover_codex_tmux_panes()`** — start from the real `codex` processes
   (`pgrep -x codex`) and walk **up** the parent chain (`ps -o ppid=`) until a
   pid matches a tmux pane's leader PID (`tmux_pane_map`). This is robust to
   nesting depth and to whatever `pane_current_command` reports. It's necessary
   because Codex commonly runs as `shell -> node wrapper -> codex`, so the
   `codex` process is a **grandchild** of the pane's leader — a direct-child
   check (`pgrep -P`) misses it, and the pane's foreground command is usually
   `node`, not `codex`. Walking up from the actual process also means Codex
   running *outside* tmux is naturally ignored (its chain never hits a pane).
2. **`recent_codex_rollouts()`** — collect `~/.codex/sessions/**/rollout-*.jsonl`
   modified in the last 24h, newest first, capped at 64. (See
   [Performance](#performance).)
3. **Link by cwd** — Codex has **no `{PID}.json`** like Claude, so we match the
   pane's working dir to the rollout's `session_meta.payload.cwd`
   (`codex_rollout_cwd` reads the first line), newest mtime wins, each rollout
   claimed by at most one pane.
4. **`parse_codex_rollout()`** — pull model, context window, tokens, cwd, last
   activity, and the last task event. Short-circuits when the file hasn't grown
   since the last poll (reuses cached values).
5. **`codex_status()`** — derive status from task events (below).
6. **No rollout yet?** Emit a **New placeholder** for the pane (see
   [gotchas](#gotchas)).

## Codex rollout format (v0.136.0)

`~/.codex/sessions/YYYY/MM/DD/rollout-<ISO-ts>-<uuid>.jsonl`. Every line:
`{"timestamp": <ISO>, "type": <...>, "payload": {...}}`. Types seen:
`session_meta`, `turn_context`, `event_msg`, `response_item`, `compacted`.

Fields we read:

| Need | Where |
|---|---|
| cwd | `session_meta.payload.cwd` |
| session id | `session_meta.payload.id` (also the filename UUID) |
| model | `turn_context.payload.model` (e.g. `gpt-5.5`) |
| context window | `event_msg`/`task_started`.`model_context_window`, and `event_msg`/`token_count`.`info.model_context_window` (e.g. `258400`) |
| tokens | `event_msg`/`token_count`.`info.last_token_usage.{input,output}_tokens` |
| turn lifecycle | `event_msg`/`task_started` and `event_msg`/`task_complete` |
| activity | each line's top-level `timestamp` |

Note: use **`last_token_usage`** (current context occupancy), not
`total_token_usage` (cumulative across turns). Because the window is read from
the file, no Codex model→window table is needed.

## Status semantics

File-based heuristic in `codex_status()`:

| Last task event | Recency | Status |
|---|---|---|
| `task_started` (no matching complete) | < 120s | **Working** (turn in progress) |
| `task_complete` | < 600s | **Input** (turn done → awaiting user) |
| either, stale | older | **Idle** |
| none + no tokens | — | **New** |
| file unchanged this poll | — | reuse previous status |

The `task_complete → Input` mapping is what surfaces "this agent is waiting on
you."

## Performance

Codex discovery does **zero filesystem work when no Codex pane is running**
(early return). When one is live: rollout files are filtered to a 24h mtime
window and capped at 64 before any first-line parsing, and `parse_codex_rollout`
reuses cached values when a file hasn't grown (idle/awaiting-input sessions don't
get re-parsed). `recent_codex_rollouts()` currently walks the whole
`~/.codex/sessions` tree to stat files — fine in practice, but a date-bucket
prune is the obvious optimization if it ever matters.

## Testing

Unit tests (`cargo test`): `codex_session_id_extracts_uuid`,
`parse_codex_rollout_extracts_fields_and_status`,
`codex_status_working_while_turn_in_progress` build synthetic rollouts and assert
parsing/status.

Live test (no token cost until you submit a prompt):

```bash
mkdir -p /tmp/codex-recon-test
tmux new-session -d -s recon-codex-test -c /tmp/codex-recon-test 'codex'
# accept the trust prompt if shown, then:
recon json | jq '.sessions[] | select(.agent=="codex")'
tmux kill-session -t recon-codex-test       # cleanup
```

A pane parked at the startup trust prompt shows as **New** (no rollout yet); once
it takes a turn it links to the rollout with real model/context/status.

## Gotchas

- **Rollout is written lazily on the first turn**, not at session start. A Codex
  sitting at its "trust this directory?" prompt has no rollout → shown as a **New
  placeholder** keyed `codex-tmux-<pane_target>`.
- **`node` wrapper + nesting**: the npm package runs `node` → native
  `@openai/codex-linux-x64/.../bin/codex`, and when launched from an interactive
  shell the chain is `bash -> node -> codex`, i.e. `codex` is a *grandchild* of
  the pane. Detection therefore walks **up** from `codex` processes rather than
  down from panes (a direct-child `pgrep -P` check misses the grandchild case).
- **No PID→session file**: linking is cwd-based, so two Codex panes in the *same*
  cwd are ambiguous (newest rollout wins). Disambiguating by process start time
  vs `session_meta.timestamp` is a future refinement.

## Pending: step 2

File-based status can't see a **mid-task tool-approval prompt** (Codex is blocked
awaiting your approval but no `task_complete` is written, so it reads as
Working). Fix = scrape the pane with `tmux capture-pane`, like Claude's
`pane_status()` does. Captured Codex TUI markers:

- Composer / awaiting-input line starts with `›` (U+203A).
- Selection menus: `› 1.`, `  2.` …
- Codex replies start with `• `.

(Claude's existing scraper looks for `❯` (U+276F) and `Esc to cancel`; Codex
differs, so it needs its own marker set.)

## File map

| File | Change |
|---|---|
| `src/session.rs` | `AgentKind`, `context_window`, and all `*_codex_*` functions |
| `src/model.rs` | Codex model display names (`gpt-5.5`, `gpt-5-codex`, `gpt-5`) |
| `src/ui.rs` | "Agent" column; title → "recon — Agent Sessions" |
| `src/app.rs` | `"agent"` field in JSON output |
| `src/cli.rs` | description mentions Codex |
| `src/view_ui.rs` | test fixture updated for new fields |
