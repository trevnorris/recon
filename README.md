# recon

A tmux-native dashboard for managing [Claude Code](https://claude.ai/claude-code) and [OpenAI Codex CLI](https://github.com/openai/codex) agents.

Run multiple Claude Code and Codex sessions in tmux, then manage them all without ever leaving the terminal — see what each agent is working on, which ones need your attention, switch between them, kill or spawn new ones, and resume past sessions. All from a single keybinding.

Both agent types appear side by side in one view, tagged by an **Agent** column (`claude` / `codex`). See [docs/codex-support.md](docs/codex-support.md) for how Codex sessions are discovered and tracked.

![recon demo](assets/demo.gif)

## Views

### Tamagotchi View (`recon view` or press `v`)

A visual dashboard where each agent is a pixel-art creature living in a room. Designed for a side monitor — glance over and instantly see who's working, sleeping, or needs attention.

Creatures are rendered as colored pixel art using half-block characters. Working and Input creatures animate; Idle and New stay still.

| State | Creature | Color |
|-------|----------|-------|
| **Working** | Happy blob with sparkles and feet | Green |
| **Input** | Angry blob with furrowed brows | Orange (pulsing) |
| **Idle** | Sleeping blob with Zzz | Blue-grey |
| **New** | Egg with spots | Cream |

- **Rooms** group agents by git repository — worktrees of the same repo share a room, while monorepo sub-projects get their own (e.g. `myapp` vs `myapp › tools/cli`) (2×2 grid, paginated)
- **Zoom** into a room with `1`-`4`, page with `j`/`k`
- **Context bar** per agent with green/yellow/red coloring

### Table View (default)

```
┌─ recon — Agent Sessions ───────────────────────────────────────────────────────────────────────────────────┐
│ #  Session         Agent   Project::Branch    Directory         Status  Model       Context  Last Activity │
│ 1  api-refactor    claude  myapp::feat/auth   ~/repos/myapp     ● Input Opus 4.6    45k/1M   2m ago        │
│ 2  debug-pipeline  claude  infra::main        ~/repos/infra     ● Work  Sonnet 4.6  12k/200k < 1m          │
│ 3  port-cli        codex   myapp::feat/auth   ~/repos/myapp     ● Input gpt-5.5     61k/258k < 1m          │
│ 4  code-review     claude  webapp::pr-452     ~/repos/webapp    ● Idle  Sonnet 4.6  90k/200k 5m ago        │
│ 5  refactor-api    codex   infra::main        ~/repos/infra     ● Work  gpt-5-codex 30k/258k < 1m          │
│ 6  new-session     codex   dotfiles::main     ~/repos/dotfiles  ● New   —           —        —             │
└────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
j/k navigate  Enter switch  / search  v view  q quit
```

- **Input** rows are highlighted — these sessions are blocked waiting for your approval
- **Working** sessions are actively streaming or running tools
- **Idle** sessions are done and waiting for your next prompt
- **New** sessions haven't had any interaction yet

## How it works

recon is built around **tmux**. Each agent (Claude Code or Codex) runs in its own tmux session.

```
┌─────────────────────────────────────────────────────────┐
│                      tmux server                        │
│                                                         │
│  ┌───────────────┐  ┌───────────────┐  ┌──────────────┐ │
│  │ session:      │  │ session:      │  │ session:     │ │
│  │ api-refactor  │  │ debug-pipe    │  │ scratch      │ │
│  │               │  │               │  │              │ │
│  │  ┌──────────┐ │  │  ┌──────────┐ │  │  ┌────────┐  │ │
│  │  │  claude  │ │  │  │  codex   │ │  │  │ claude │  │ │
│  │  └──────────┘ │  │  └──────────┘ │  │  └────────┘  │ │
│  └───────┬───────┘  └───────┬───────┘  └───────┬──────┘ │
│          │                  │                  │        │
└──────────┼──────────────────┼──────────────────┼────────┘
           │                  │                  │
           ▼                  ▼                  ▼
     ┌──────────────────────────────────────────────────┐
     │                  recon (TUI)                     │
     │                                                  │
     │   reads:                                         │
     │    • tmux list-panes → PID, session name         │
     │    • ~/.claude/sessions/{PID}.json    (claude)   │
     │    • ~/.claude/projects/…/*.jsonl     (claude)   │
     │    • ~/.codex/sessions/…/rollout-*.jsonl (codex) │
     │    • tmux capture-pane → status bar text         │
     └──────────────────────────────────────────────────┘
```

**Status detection** inspects each agent's TUI at the bottom of its tmux pane. Claude Code:

| Status bar text | State |
|---|---|
| `esc to interrupt` | **Working** — streaming response or running a tool |
| `Esc to cancel` | **Input** — permission prompt, waiting for you |
| anything else | **Idle** — waiting for your next prompt |
| *(0 tokens)* | **New** — no interaction yet |

Codex status is derived primarily from its rollout file (turn started → **Working**, turn complete → **Input**), with a pane scrape to catch what the file can't express — `esc to interrupt` → **Working**, a `› N.` selection menu (the trust prompt or a tool-approval prompt) → **Input**. See [docs/codex-support.md](docs/codex-support.md) for the full rollout format and markers.

**Session matching** uses `~/.claude/sessions/{PID}.json` files that Claude Code writes, linking each process to its session ID — no `ps` parsing or CWD-based heuristics. Codex has no such PID file, so its panes are matched to rollout files by working directory (walking up the process tree from the `codex` process to its tmux pane).

## Install

```bash
cargo install --path .
```

Requires tmux and at least one of [Claude Code](https://claude.ai/claude-code) or [OpenAI Codex CLI](https://github.com/openai/codex).

## Usage

```bash
recon                                        # Table dashboard
recon view                                   # Tamagotchi visual dashboard
recon json                                   # JSON output (for scripting)
recon launch                                 # Create a new claude session (background)
recon launch --name foo --cwd ~/repos/myapp  # Custom name and directory
recon launch --command "claude --model sonnet" --attach  # Custom command, attach to session
recon launch --tag env:staging --tag role:reviewer       # Tag a session (key:value metadata)
recon json --tag role:reviewer               # Filter JSON output by tag (must match all)
recon new                                    # Interactive new session form
recon resume                                 # Interactive resume picker
recon resume --id <session-id>               # Resume a specific session
recon resume --id <session-id> --name foo    # Resume with a custom tmux session name
recon next                                   # Jump to the next agent waiting for input
recon park                                   # Save all live sessions to disk
recon unpark                                 # Restore previously parked sessions
```

### Keybindings — Table View

| Key | Action |
|---|---|
| `j` / `k` | Navigate sessions |
| `Enter` | Switch to selected tmux session |
| `/` | Search / filter sessions by name |
| `i` / `Tab` | Jump to next agent waiting for input |
| `x` | Kill selected session |
| `v` | Switch to Tamagotchi view |
| `q` / `Esc` | Quit (Esc clears filter first) |

### Keybindings — Tamagotchi View

| Key | Action |
|---|---|
| `1`-`4` | Zoom into room |
| `/` | Search / filter sessions by name |
| `j` / `k` | Previous / next page |
| `h` / `l` | Select agent (when zoomed) |
| `Enter` | Switch to selected agent (when zoomed) |
| `x` | Kill selected agent (when zoomed) |
| `n` | New session in room (when zoomed) |
| `Esc` | Zoom out (or quit) |
| `v` | Switch to table view |
| `q` | Quit |

## tmux config

The included `tmux.conf` provides keybindings to open recon as a popup overlay:

```bash
# Add to your ~/.tmux.conf
bind g display-popup -E -w 80% -h 60% "recon"        # prefix + g → dashboard
bind n display-popup -E -w 80% -h 60% "recon new"    # prefix + n → new session
bind r display-popup -E -w 80% -h 60% "recon resume" # prefix + r → resume picker
bind i run-shell "recon next"                         # prefix + i → jump to next input agent
bind X confirm-before -p "Kill session #S? (y/n)" kill-session
```

This lets you pop open the dashboard from any tmux session, pick a session with `Enter`, and jump straight to it.

## Known Limitations

- **`/clear` resets session tracking** — Claude Code's `/clear` command creates a new JSONL file without updating the session-to-process mapping. After `/clear`, recon may show stale data (old tokens, old timestamps) until the session is restarted. Workaround: kill the session in recon and create a new one.

## Contribution Policy

This project is not accepting code contributions (Pull Requests) at this time.

Due to the sensitive nature of reconnaissance and session tracking, I prefer to maintain full control over the codebase to ensure security and auditability.

Ideas and feedback are welcome! Please open an [Issue](https://github.com/gavraz/recon/issues) if you have a feature request or have found a bug. If I like an idea, I will implement it myself.

## License

MIT
