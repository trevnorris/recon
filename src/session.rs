use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::model;

/// Maximum bytes per JSONL line before discarding.
/// Prevents OOM from malicious files with unbounded lines.
const MAX_LINE_BYTES: usize = 10 * 1024 * 1024; // 10 MB

/// Read a line with a cap on allocation. Uses fill_buf/consume to avoid
/// allocating beyond the cap. Returns Ok(0) at EOF. Overlong lines are
/// consumed and discarded (buf left empty, positive byte count returned
/// so callers can distinguish from EOF).
pub(crate) fn read_line_capped<R: Read>(
    reader: &mut BufReader<R>,
    buf: &mut String,
) -> std::io::Result<usize> {
    let mut raw = Vec::new();
    let mut overflowed = false;
    let mut total_consumed = 0usize;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }

        let newline_pos = available.iter().position(|&b| b == b'\n');
        let chunk_end = newline_pos.map(|p| p + 1).unwrap_or(available.len());

        if !overflowed {
            if raw.len() + chunk_end <= MAX_LINE_BYTES {
                raw.extend_from_slice(&available[..chunk_end]);
            } else {
                overflowed = true;
                raw = Vec::new();
                buf.clear(); // ensure buf is empty on overflow even if caller didn't pre-clear
            }
        }

        total_consumed += chunk_end;
        reader.consume(chunk_end);

        if newline_pos.is_some() {
            break;
        }
    }

    if total_consumed == 0 {
        return Ok(0); // EOF
    }

    if !overflowed {
        *buf = String::from_utf8(raw).unwrap_or_default();
    }

    Ok(total_consumed)
}

/// Validate that a CWD path is safe to pass to external commands.
/// Must be absolute and resolve to an existing directory.
pub(crate) fn validate_cwd(cwd: &str) -> bool {
    let path = Path::new(cwd);
    path.is_absolute() && path.is_dir()
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionStatus {
    New,
    Working,
    Idle,
    Input,
}

impl SessionStatus {
    pub fn label(&self) -> &str {
        match self {
            SessionStatus::New => "New",
            SessionStatus::Working => "Working",
            SessionStatus::Idle => "Idle",
            SessionStatus::Input => "Input",
        }
    }
}

/// Which agent CLI a session belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    Claude,
    Codex,
}

impl AgentKind {
    pub fn label(&self) -> &str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub session_id: String,
    pub project_name: String,
    pub branch: Option<String>,
    pub cwd: String,
    pub relative_dir: Option<String>,
    pub tmux_session: Option<String>,
    pub pane_target: Option<String>,
    pub model: Option<String>,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub status: SessionStatus,
    pub pid: Option<i32>,
    pub effort: Option<String>,
    pub last_activity: Option<String>,
    pub started_at: u64,
    pub jsonl_path: PathBuf,
    pub last_file_size: u64,
    pub tags: HashMap<String, String>,
    /// Which agent CLI this session belongs to (Claude or Codex).
    pub agent_kind: AgentKind,
    /// Explicit context-window size in tokens. When set (e.g. read from a Codex
    /// rollout), it overrides the model-name lookup. `None` falls back to
    /// `model::context_window`.
    pub context_window: Option<u64>,
}

impl Session {
    pub fn room_id(&self) -> String {
        match &self.relative_dir {
            Some(dir) => format!("{} \u{203A} {}", self.project_name, dir),
            None => self.project_name.clone(),
        }
    }

    /// Effective context-window size: explicit override (e.g. from a Codex
    /// rollout) if present, otherwise the model-name lookup.
    fn effective_window(&self) -> u64 {
        match self.context_window {
            Some(w) if w > 0 => w,
            _ => self
                .model
                .as_deref()
                .map(model::context_window)
                .unwrap_or(200_000),
        }
    }

    pub fn token_display(&self) -> String {
        let used = self.total_input_tokens + self.total_output_tokens;
        format!("{}k / {}", used / 1000, format_window(self.effective_window()))
    }

    pub fn token_ratio(&self) -> f64 {
        let used = self.total_input_tokens + self.total_output_tokens;
        let window = self.effective_window();
        if window == 0 {
            return 0.0;
        }
        used as f64 / window as f64
    }

    pub fn model_display(&self) -> String {
        match &self.model {
            Some(m) => model::format_with_effort(m, self.effort.as_deref().unwrap_or("")),
            None => "—".to_string(),
        }
    }
}

pub fn format_window(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{}M", tokens / 1_000_000)
    } else {
        format!("{}k", tokens / 1000)
    }
}

/// Discover sessions by scanning JSONL files, then matching to live tmux panes.
pub fn discover_sessions(prev_sessions: &HashMap<String, Session>) -> Vec<Session> {
    let claude_dir = match dirs::home_dir() {
        Some(h) => h.join(".claude").join("projects"),
        None => return vec![],
    };

    if !claude_dir.exists() {
        return vec![];
    }

    // Build the live session map: session_id → (pid, tmux_name, started_at)
    // by joining ~/.claude/sessions/{PID}.json with tmux pane info.
    let live_map = build_live_session_map();

    let mut sessions: Vec<Session> = Vec::new();
    let mut matched_session_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    // Scan all JSONL files across project directories.
    // No mtime cutoff needed — the live_map check (below) already filters out
    // dead sessions, and skipping the stat() call is faster than doing it.
    let entries = match fs::read_dir(&claude_dir) {
        Ok(e) => e,
        Err(_) => return vec![],
    };

    for entry in entries.flatten() {
        let project_dir = entry.path();
        if !project_dir.is_dir() {
            continue;
        }

        let jsonl_files = match fs::read_dir(&project_dir) {
            Ok(e) => e,
            Err(_) => continue,
        };

        for jentry in jsonl_files.flatten() {
            let path = jentry.path();
            if path.is_dir() {
                continue;
            }
            if !path.extension().map(|e| e == "jsonl").unwrap_or(false) {
                continue;
            }

            let session_id = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();

            // Look up in live map — skip if no live process
            let live = match live_map.get(&session_id) {
                Some(l) => l,
                None => continue,
            };

            // Same session_id can appear in multiple project dirs (e.g. session
            // started in one CWD then moved to a worktree). Prefer the larger file.
            if matched_session_ids.contains(&session_id) {
                if let Some(existing) = sessions.iter_mut().find(|s| s.session_id == session_id) {
                    let existing_size = existing.jsonl_path.metadata().ok().map(|m| m.len()).unwrap_or(0);
                    let new_size = path.metadata().ok().map(|m| m.len()).unwrap_or(0);
                    if new_size > existing_size {
                        let prev = prev_sessions.get(&session_id);
                        let info = parse_jsonl(
                            &path,
                            prev.map(|s| s.last_file_size).unwrap_or(0),
                            prev.map(|s| s.total_input_tokens).unwrap_or(0),
                            prev.map(|s| s.total_output_tokens).unwrap_or(0),
                            prev.and_then(|s| s.model.clone()),
                            prev.and_then(|s| s.effort.clone()),
                            prev.and_then(|s| s.last_activity.clone()),
                        );
                        let cwd = info.cwd
                            .or_else(|| prev.map(|s| s.cwd.clone()))
                            .unwrap_or_else(|| decode_project_path(&project_dir));
                        let (project_name, relative_dir, branch) = git_project_info(&cwd);
                        existing.project_name = project_name;
                        existing.relative_dir = relative_dir;
                        existing.branch = branch;
                        existing.cwd = cwd;
                        existing.model = info.model;
                        existing.effort = info.effort;
                        existing.total_input_tokens = info.input_tokens;
                        existing.total_output_tokens = info.output_tokens;
                        existing.last_activity = info.last_activity;
                        existing.jsonl_path = path;
                        existing.last_file_size = info.file_size;
                    }
                }
                continue;
            }

            // Incremental JSONL parsing
            let prev = prev_sessions.get(&session_id);
            let info = parse_jsonl(
                &path,
                prev.map(|s| s.last_file_size).unwrap_or(0),
                prev.map(|s| s.total_input_tokens).unwrap_or(0),
                prev.map(|s| s.total_output_tokens).unwrap_or(0),
                prev.and_then(|s| s.model.clone()),
                prev.and_then(|s| s.effort.clone()),
                prev.and_then(|s| s.last_activity.clone()),
            );

            let cwd = info
                .cwd
                .or_else(|| prev.map(|s| s.cwd.clone()))
                .unwrap_or_else(|| decode_project_path(&project_dir));
            let (project_name, relative_dir, branch) = git_project_info(&cwd);

            let status = determine_status(
                &path,
                info.input_tokens,
                info.output_tokens,
                Some(&live.pane_target),
            );

            matched_session_ids.insert(session_id.clone());

            let tags = read_tmux_tags(&live.tmux_session);
            sessions.push(Session {
                session_id,
                project_name,
                branch,
                cwd,
                relative_dir,
                tmux_session: Some(live.tmux_session.clone()),
                pane_target: Some(live.pane_target.clone()),
                model: info.model,
                effort: info.effort,
                total_input_tokens: info.input_tokens,
                total_output_tokens: info.output_tokens,
                status,
                pid: Some(live.pid),
                last_activity: info.last_activity,
                started_at: live.started_at,
                jsonl_path: path,
                last_file_size: info.file_size,
                tags,
                agent_kind: AgentKind::Claude,
                context_window: None,
            });
        }
    }

    // Handle live sessions with no direct JSONL name match.
    // This covers two cases:
    //   1. Brand-new sessions (no JSONL yet) → show as New placeholder
    //   2. Resumed sessions (claude --resume creates a new session-id in the session file
    //      but continues appending to the original JSONL) → find via lsof, show real data
    //
    // Dedup by PID, not tmux session name. Multiple Claude instances can share
    // a tmux session (e.g. two panes). Deduping by session name would silently
    // hide the second instance. PID is the unique identifier per Claude process,
    // so each instance gets its own stable entry in the table — even if the TUI
    // shows duplicate session names.
    let known_pids: std::collections::HashSet<i32> = sessions
        .iter()
        .filter_map(|s| s.pid)
        .collect();

    for (session_id_key, live) in &live_map {
        if known_pids.contains(&live.pid) {
            continue;
        }

        // For sessions that have a real session-id (not the "tmux-{name}" placeholder),
        // try to find the JSONL via resume detection. This handles resumed sessions
        // where the session file's session-id doesn't match the original JSONL filename.
        //
        // However, if the session was /reset after being resumed, the ps args still
        // show the old --resume ID while a new JSONL exists. In that case, the resume
        // JSONL is stale. We detect this: if the resumed JSONL's session-id matches
        // the session_id_key (from {PID}.json), the resume is current; otherwise
        // /reset happened and we skip the stale resume path.
        let jsonl_path = if !session_id_key.starts_with("tmux-") {
            let cached = prev_sessions
                .get(session_id_key.as_str())
                .filter(|s| !s.jsonl_path.as_os_str().is_empty())
                .map(|s| s.jsonl_path.clone());
            cached.or_else(|| find_jsonl_for_resumed_session(&live.tmux_session, live.pid))
        } else {
            None
        };

        let resolved_path = jsonl_path;

        // Mark as claimed so other sessions in the same dir don't grab the same JSONL
        if let Some(ref path) = resolved_path {
            if let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().to_string()) {
                matched_session_ids.insert(stem);
            }
        }

        if let Some(path) = resolved_path {
            let prev = prev_sessions.get(session_id_key.as_str());
            let info = parse_jsonl(
                &path,
                prev.map(|s| s.last_file_size).unwrap_or(0),
                prev.map(|s| s.total_input_tokens).unwrap_or(0),
                prev.map(|s| s.total_output_tokens).unwrap_or(0),
                prev.and_then(|s| s.model.clone()),
                prev.and_then(|s| s.effort.clone()),
                prev.and_then(|s| s.last_activity.clone()),
            );

            let cwd = info.cwd.clone().unwrap_or_else(|| live.pane_cwd.clone());
            let (project_name, relative_dir, branch) = git_project_info(&cwd);

            let status = determine_status(
                &path,
                info.input_tokens,
                info.output_tokens,
                Some(&live.pane_target),
            );

            let tags = read_tmux_tags(&live.tmux_session);
            sessions.push(Session {
                session_id: session_id_key.clone(),
                project_name,
                relative_dir,
                branch,
                cwd,
                tmux_session: Some(live.tmux_session.clone()),
                pane_target: Some(live.pane_target.clone()),
                model: info.model,
                effort: info.effort,
                total_input_tokens: info.input_tokens,
                total_output_tokens: info.output_tokens,
                status,
                pid: Some(live.pid),
                last_activity: info.last_activity,
                started_at: live.started_at,
                jsonl_path: path,
                last_file_size: info.file_size,
                tags,
                agent_kind: AgentKind::Claude,
                context_window: None,
            });
        } else {
            // No JSONL found — brand-new session, show as New placeholder
            let (project_name, relative_dir, branch) = git_project_info(&live.pane_cwd);
            let tags = read_tmux_tags(&live.tmux_session);
            sessions.push(Session {
                session_id: session_id_key.clone(),
                project_name,
                relative_dir,
                branch,
                cwd: live.pane_cwd.clone(),
                tmux_session: Some(live.tmux_session.clone()),
                pane_target: Some(live.pane_target.clone()),
                model: None,
                effort: None,
                total_input_tokens: 0,
                total_output_tokens: 0,
                status: SessionStatus::New,
                pid: Some(live.pid),
                last_activity: None,
                started_at: live.started_at,
                jsonl_path: PathBuf::new(),
                last_file_size: 0,
                tags,
                agent_kind: AgentKind::Claude,
                context_window: None,
            });
        }
    }

    // Append live Codex sessions (matched by cwd to their rollout files).
    sessions.extend(discover_codex_sessions(prev_sessions));

    // Sort by last activity at minute resolution (most recent first),
    // then by started_at as tiebreaker. Truncating to the minute prevents
    // the table from reordering on every poll cycle.
    sessions.sort_by(|a, b| {
        truncate_to_minute(&b.last_activity)
            .cmp(&truncate_to_minute(&a.last_activity))
            .then(b.started_at.cmp(&a.started_at))
    });
    sessions
}

/// Truncate an ISO timestamp to minute resolution for stable sorting.
/// "2026-03-19T21:25:34.098Z" → Some("2026-03-19T21:25")
fn truncate_to_minute(ts: &Option<String>) -> Option<String> {
    ts.as_ref().map(|s| s.get(..16).unwrap_or(s).to_string())
}

/// Info about a live claude session, built from tmux + session files.
struct LiveSessionInfo {
    pid: i32,
    tmux_session: String,
    pane_target: String,
    pane_cwd: String,
    started_at: u64,
}

/// Build a map from JSONL session_id → live session info.
///
/// Joins two sources:
///   1. tmux list-panes: PID → (tmux_session, pane_cwd) for panes running claude
///   2. ~/.claude/sessions/{PID}.json: PID → (session_id, started_at)
fn build_live_session_map() -> HashMap<String, LiveSessionInfo> {
    let pid_session_map = read_pid_session_map();
    let tmux_panes = discover_claude_tmux_panes();

    let mut map = HashMap::new();
    for (pid, tmux_session, pane_target, pane_cwd) in tmux_panes {
        if let Some(info) = pid_session_map.get(&pid) {
            map.insert(
                info.session_id.clone(),
                LiveSessionInfo {
                    pid,
                    tmux_session,
                    pane_target,
                    pane_cwd,
                    started_at: info.started_at,
                },
            );
        } else {
            // Tmux pane running claude but no session file yet (just started).
            // Use pane_target (not tmux session name) as placeholder key so that
            // two Claude panes in the same tmux session don't collide.
            map.insert(
                format!("tmux-{pane_target}"),
                LiveSessionInfo {
                    pid,
                    tmux_session,
                    pane_target,
                    pane_cwd,
                    started_at: 0,
                },
            );
        }
    }
    map
}

#[derive(Debug)]
struct ParsedInfo {
    input_tokens: u64,
    output_tokens: u64,
    model: Option<String>,
    effort: Option<String>,
    cwd: Option<String>,
    last_activity: Option<String>,
    file_size: u64,
}

use std::sync::Mutex;
use std::time::Instant;

struct GitInfo {
    repo_name: String,
    relative_dir: Option<String>,
    branch: Option<String>,
    fetched_at: Instant,
}

static GIT_CACHE: Mutex<Option<HashMap<String, GitInfo>>> = Mutex::new(None);

const GIT_CACHE_TTL: Duration = Duration::from_secs(30);

/// Get the git project name, relative_dir, and branch for a directory (cached for 30s).
fn git_project_info(cwd: &str) -> (String, Option<String>, Option<String>) {
    if !validate_cwd(cwd) {
        let fallback = Path::new(cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| cwd.to_string());
        return (fallback, None, None);
    }

    {
        let cache = GIT_CACHE.lock().unwrap();
        if let Some(info) = cache.as_ref().and_then(|c| c.get(cwd)) {
            if info.fetched_at.elapsed() < GIT_CACHE_TTL {
                return (info.repo_name.clone(), info.relative_dir.clone(), info.branch.clone());
            }
        }
    }

    let repo_name = fetch_git_repo_name(cwd);
    let relative_dir = fetch_relative_dir(cwd);
    let branch = fetch_git_branch(cwd);

    let mut cache = GIT_CACHE.lock().unwrap();
    if cache.is_none() {
        *cache = Some(HashMap::new());
    }
    cache.as_mut().unwrap().insert(
        cwd.to_string(),
        GitInfo {
            repo_name: repo_name.clone(),
            relative_dir: relative_dir.clone(),
            branch: branch.clone(),
            fetched_at: Instant::now(),
        },
    );
    (repo_name, relative_dir, branch)
}

fn fetch_git_repo_name(cwd: &str) -> String {
    // Use --git-common-dir to get a stable name across worktrees
    fetch_canonical_repo_name(cwd).unwrap_or_else(|| {
        Path::new(cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| cwd.to_string())
    })
}

/// Get the canonical repo name from --git-common-dir (stable across worktrees).
fn fetch_canonical_repo_name(cwd: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let common = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let common_path = if Path::new(&common).is_absolute() {
        PathBuf::from(&common)
    } else {
        PathBuf::from(cwd).join(&common)
    };
    let resolved = common_path.canonicalize().unwrap_or(common_path);
    let repo_root = if resolved.file_name().map(|n| n == ".git").unwrap_or(false) {
        resolved.parent()?
    } else {
        &resolved
    };
    repo_root.file_name().map(|n| n.to_string_lossy().to_string())
}

fn fetch_git_branch(cwd: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() || branch == "HEAD" {
        None
    } else {
        Some(branch)
    }
}

/// Compute the relative path from the git worktree root to the CWD.
///
/// Returns None if CWD is the worktree root (or not a git repo).
///   /repos/line5              → None
///   /repos/line5/tools/solo   → Some("tools/solo")
fn fetch_relative_dir(cwd: &str) -> Option<String> {
    let toplevel = match std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--show-toplevel"])
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return None,
    };

    // Canonicalize both paths to resolve symlinks (e.g. /tmp → /private/tmp on macOS)
    let cwd_resolved = Path::new(cwd)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(cwd));
    let top_resolved = Path::new(&toplevel)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(&toplevel));
    let relative = cwd_resolved
        .strip_prefix(&top_resolved)
        .unwrap_or(Path::new(""));

    if relative.as_os_str().is_empty() || relative == Path::new(".") {
        None
    } else {
        Some(relative.display().to_string())
    }
}

/// Decode an encoded project directory name back to a path.
/// `-Users-gavra-repos-yaba` -> `/Users/gavra/repos/yaba`
/// This is a best-effort reverse of the encoding (ambiguous for `.` and `_`).
fn decode_project_path(project_dir: &Path) -> String {
    let name = project_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    // The encoded name replaces / with -, so the first char is always -
    // Convert back: leading - becomes /, internal - becomes /
    // This is lossy (can't distinguish original - from / or . or _) but good enough
    if name.starts_with('-') {
        name.replacen('-', "/", 1)
            .replace('-', "/")
    } else {
        name
    }
}

/// Minimal serde structs for JSONL parsing.
#[derive(Deserialize)]
struct JsonlEntry {
    #[serde(default)]
    message: Option<MessageEntry>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct MessageEntry {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<UsageEntry>,
}

#[derive(Deserialize)]
struct UsageEntry {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

/// Parse JSONL file, incrementally if possible.
fn parse_jsonl(
    path: &Path,
    prev_file_size: u64,
    prev_input: u64,
    prev_output: u64,
    prev_model: Option<String>,
    prev_effort: Option<String>,
    prev_activity: Option<String>,
) -> ParsedInfo {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return ParsedInfo {
                input_tokens: prev_input,
                output_tokens: prev_output,
                model: prev_model,
                effort: prev_effort,
                cwd: None,
                last_activity: prev_activity,
                file_size: 0,
            }
        }
    };

    let file_size = file.metadata().map(|m| m.len()).unwrap_or(0);

    if file_size == prev_file_size && prev_file_size > 0 {
        return ParsedInfo {
            input_tokens: prev_input,
            output_tokens: prev_output,
            model: prev_model,
            effort: prev_effort,
            cwd: None,
            last_activity: prev_activity,
            file_size,
        };
    }

    let mut reader = BufReader::new(file);
    let mut total_input = prev_input;
    let mut total_output = prev_output;
    let mut model = prev_model;
    let mut effort = prev_effort;
    let mut last_activity = prev_activity;
    let mut cwd = None;

    if prev_file_size > 0 {
        let _ = reader.seek(SeekFrom::Start(prev_file_size));
    } else {
        total_input = 0;
        total_output = 0;
        model = None;
        effort = None;
        last_activity = None;
    }

    let mut line = String::new();
    loop {
        line.clear();
        match read_line_capped(&mut reader, &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }

        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("\"type\"") {
            continue;
        }

        if trimmed.contains("\"type\":\"assistant\"") {
            // Skip synthetic entries — they have 0 tokens and overwrite real data
            if trimmed.contains("\"<synthetic>\"") {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<JsonlEntry>(trimmed) {
                if let Some(ts) = entry.timestamp {
                    last_activity = Some(ts);
                }
                if entry.cwd.is_some() {
                    cwd = entry.cwd;
                }
                if let Some(msg) = entry.message {
                    if let Some(m) = msg.model {
                        model = Some(m);
                    }
                    if let Some(usage) = msg.usage {
                        total_input = usage.input_tokens
                            + usage.cache_creation_input_tokens
                            + usage.cache_read_input_tokens;
                        total_output = usage.output_tokens;
                    }
                }
            }
        } else if trimmed.contains("\"type\":\"user\"") || trimmed.contains("\"type\":\"system\"") {
            if let Ok(entry) = serde_json::from_str::<JsonlEntry>(trimmed) {
                if let Some(ts) = entry.timestamp {
                    last_activity = Some(ts);
                }
                if entry.cwd.is_some() {
                    cwd = entry.cwd;
                }
            }
            // Extract model + effort from /model command stdout recorded in JSONL:
            //   "Set model to Opus 4.6 (1M context) (default) with max effort"
            //   "Set model to Sonnet 4.6"
            if trimmed.contains("<local-command-stdout>Set model to")
                && !trimmed.contains("toolUseResult")
                && !trimmed.contains("tool_result")
            {
                let stdout_pos = trimmed.find("<local-command-stdout>Set model to").unwrap();
                let tag_end = stdout_pos + "<local-command-stdout>Set model to".len();
                let raw_remainder = &trimmed[tag_end..];
                // Truncate at closing tag
                let raw_remainder = raw_remainder
                    .find("</local-command-stdout>")
                    .map_or(raw_remainder, |end| &raw_remainder[..end]);
                let remainder = strip_ansi(raw_remainder);
                let remainder = remainder.trim();

                // Extract effort if present ("with <effort> effort")
                let (model_part, new_effort) = if let Some(wp) = remainder.find("with ") {
                    let after_with = &remainder[wp + 5..];
                    let eff = after_with.find(" effort")
                        .map(|end| after_with[..end].trim().to_string())
                        .filter(|s| !s.is_empty());
                    (&remainder[..wp], eff)
                } else {
                    (&remainder[..], None)
                };
                if let Some(e) = new_effort {
                    effort = Some(e);
                }

                // Extract model: strip suffixes like "(1M context)" and "(default)"
                let model_name = model_part
                    .trim()
                    .trim_end_matches("(default)")
                    .trim()
                    .trim_end_matches("(1M context)")
                    .trim()
                    .trim_end_matches("(200k context)")
                    .trim();
                if let Some(id) = model::id_from_display_name(model_name) {
                    model = Some(id.to_string());
                }
            }
        }
    }

    ParsedInfo {
        input_tokens: total_input,
        output_tokens: total_output,
        model,
        effort,
        cwd,
        last_activity,
        file_size,
    }
}

/// For a resumed session, find the original JSONL by locating the session-id
/// that `claude --resume` was called with.
///
/// `claude --resume <orig-id>` writes a new session-id to its session file but
/// continues appending to the original JSONL (named after the old session-id).
///
/// Strategy (in order):
///  1. Read `RECON_RESUMED_FROM` from the tmux session environment — set by
///     `recon --resume` at session creation time. Reliable and zero-overhead.
///  2. Fall back to parsing `ps` args for sessions started outside of recon
///     (e.g. the user ran `claude --resume <id>` in a tmux session manually).
fn find_jsonl_for_resumed_session(tmux_session: &str, pid: i32) -> Option<PathBuf> {
    // Try tmux environment variable first (set by recon --resume)
    let original_id = read_tmux_env(tmux_session, "RECON_RESUMED_FROM")
        // Fall back to parsing ps args
        .or_else(|| parse_resume_id_from_ps(pid))?;

    find_jsonl_by_session_id(&original_id)
}

/// Read a variable from a tmux session's environment table.
fn read_tmux_env(session_name: &str, var: &str) -> Option<String> {
    let output = std::process::Command::new("tmux")
        .args(["show-environment", "-t", session_name, var])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }
    // Output format: "VAR=value\n"
    let line = String::from_utf8_lossy(&output.stdout);
    line.trim().split_once('=').map(|(_, v)| v.to_string())
}

/// Read RECON_TAGS from a tmux session's environment and parse into key:value pairs.
fn read_tmux_tags(session_name: &str) -> HashMap<String, String> {
    read_tmux_env(session_name, "RECON_TAGS")
        .map(|val| {
            val.split(',')
                .filter_map(|tag| tag.split_once(':').map(|(k, v)| (k.to_string(), v.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Parse `--resume <session-id>` from the process command line via ps.
/// Fallback for sessions not created by `recon --resume`.
fn parse_resume_id_from_ps(pid: i32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .output()
        .ok()?;

    let args = String::from_utf8_lossy(&output.stdout);
    args.trim()
        .split_whitespace()
        .skip_while(|&a| a != "--resume")
        .nth(1)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Strip ANSI escape sequences from a string.
/// Handles both raw ESC byte (\x1b[...m) and JSON-encoded form (\\u001b[...m).
fn strip_ansi(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Raw ESC byte: skip until 'm'
            for next in chars.by_ref() {
                if next == 'm' { break; }
            }
        } else if c == '\\' && chars.peek() == Some(&'u') {
            // Check for JSON-escaped \\u001b
            let rest: String = chars.clone().take(5).collect();
            if rest.starts_with("u001b") || rest.starts_with("u001B") {
                // Consume "u001b" (5 chars)
                for _ in 0..5 { chars.next(); }
                // Skip the ANSI parameter sequence until 'm'
                for next in chars.by_ref() {
                    if next == 'm' { break; }
                }
            } else {
                result.push(c);
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Find the JSONL file for a given session-id by scanning all project directories.
fn find_jsonl_by_session_id(session_id: &str) -> Option<PathBuf> {
    let projects_dir = dirs::home_dir()?.join(".claude").join("projects");
    let mut best: Option<(PathBuf, u64)> = None;
    for entry in fs::read_dir(&projects_dir).ok()?.flatten() {
        let candidate = entry.path().join(format!("{session_id}.jsonl"));
        if candidate.exists() {
            let size = candidate.metadata().ok().map(|m| m.len()).unwrap_or(0);
            if best.as_ref().map_or(true, |(_, s)| size > *s) {
                best = Some((candidate, size));
            }
        }
    }
    best.map(|(p, _)| p)
}

/// Find the cwd used by an existing session (by scanning its JSONL for a cwd entry).
/// Used by the resume command to start the tmux session in the right directory.
/// Return session-id → tmux info for all currently live claude sessions.
/// Used by the resume picker to filter out still-running sessions.
pub fn build_live_session_map_public() -> HashMap<String, String> {
    build_live_session_map()
        .into_iter()
        .map(|(id, info)| (id, info.tmux_session))
        .collect()
}

/// Check if a session ID (JSONL-based) is already running in tmux.
/// Returns the pane target (session:window.pane) if found.
pub fn find_live_tmux_for_session(session_id: &str) -> Option<String> {
    let live_map = build_live_session_map();

    // Direct match: PID file's session_id == the one we're looking for.
    if let Some(info) = live_map.get(session_id) {
        return Some(info.pane_target.clone());
    }

    // Resumed session: RECON_RESUMED_FROM env var matches.
    for (_, info) in &live_map {
        if let Some(orig_id) = read_tmux_env(&info.tmux_session, "RECON_RESUMED_FROM") {
            if orig_id == session_id {
                return Some(info.pane_target.clone());
            }
        }
    }

    None
}

pub fn find_session_cwd(session_id: &str) -> Option<String> {
    let projects_dir = dirs::home_dir()?.join(".claude").join("projects");
    for entry in fs::read_dir(&projects_dir).ok()?.flatten() {
        let jsonl_path = entry.path().join(format!("{session_id}.jsonl"));
        if !jsonl_path.exists() {
            continue;
        }
        let file = fs::File::open(&jsonl_path).ok()?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        for _ in 0..20 {
            line.clear();
            match read_line_capped(&mut reader, &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if let Some(cwd) = v.get("cwd").and_then(|c| c.as_str()) {
                    return Some(cwd.to_string());
                }
            }
        }
    }
    None
}

/// Determine session status from file recency and token counts.
/// - New: no tokens yet (never interacted)
/// - Working: JSONL modified in last 5s
/// - Input: last activity within 10 minutes (active conversation, waiting for user)
/// - Idle: last activity older than 10 minutes
fn determine_status(_path: &Path, input_tokens: u64, output_tokens: u64, pane_target: Option<&str>) -> SessionStatus {
    // tmux pane content is the source of truth for active sessions
    if let Some(target) = pane_target {
        let pane = pane_status(target);
        // Only show New if pane also looks idle (no active streaming)
        if input_tokens == 0 && output_tokens == 0 && pane == SessionStatus::Idle {
            return SessionStatus::New;
        }
        return pane;
    }

    if input_tokens == 0 && output_tokens == 0 {
        SessionStatus::New
    } else {
        SessionStatus::Idle
    }
}

/// Determine status by inspecting the Claude Code TUI pane content.
///
/// Scans the last few non-empty lines bottom-up looking for:
///   - Working: a line starting with a Unicode spinner (✽✢✳✶⏺) that also
///     contains "…" — these are thinking/tool-execution progress indicators
///   - Input: "Esc to cancel" on the last line, or a selection menu ("❯ N.")
///   - Idle: anything else
fn pane_status(pane_target: &str) -> SessionStatus {
    let output = match std::process::Command::new("tmux")
        .args(["capture-pane", "-t", pane_target, "-p"])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return SessionStatus::Idle,
    };

    let content = String::from_utf8_lossy(&output.stdout);

    let mut lines_checked = 0;
    for line in content.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Input: permission prompt on the very last non-empty line
        if lines_checked == 0 && trimmed.contains("Esc to cancel") {
            return SessionStatus::Input;
        }

        // Working: line starts with a spinner character and contains "…"
        // Spinners: ✽(U+273D) ✢(U+2722) ✳(U+2733) ✶(U+2736) ⏺(U+23FA)
        if let Some(first) = trimmed.chars().next() {
            if is_spinner(first) && trimmed.contains('\u{2026}') {
                return SessionStatus::Working;
            }
        }

        // Input: selection-style permission prompts ("❯ N.")
        if let Some(pos) = trimmed.find('\u{276F}') { // ❯
            let after = trimmed[pos + '\u{276F}'.len_utf8()..].trim_start();
            if after.starts_with(|c: char| c.is_ascii_digit()) {
                return SessionStatus::Input;
            }
        }

        lines_checked += 1;
        if lines_checked >= 10 {
            break;
        }
    }

    SessionStatus::Idle
}

/// Check if a character is a Claude Code activity indicator.
/// Covers dingbat spinners (✽✢✳✶✻ etc.), record symbol (⏺),
/// and middle dot (·) used for progress lines.
fn is_spinner(c: char) -> bool {
    matches!(c,
        '\u{2720}'..='\u{2767}' | // Dingbats: ✽✢✳✶✻✺✴✵ etc.
        '\u{23FA}'              | // ⏺ (record)
        '\u{00B7}'                // · (middle dot, used for progress)
    )
}

// --- Live session discovery ---

struct SessionFileInfo {
    session_id: String,
    started_at: u64,
}

/// Read ~/.claude/sessions/{PID}.json files to build a PID → session info map.
fn read_pid_session_map() -> HashMap<i32, SessionFileInfo> {
    let sessions_dir = match dirs::home_dir() {
        Some(h) => h.join(".claude").join("sessions"),
        None => return HashMap::new(),
    };

    let entries = match fs::read_dir(&sessions_dir) {
        Ok(e) => e,
        Err(_) => return HashMap::new(),
    };

    let mut map = HashMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let (Some(pid), Some(sid)) = (
                        v.get("pid").and_then(|p| p.as_i64()),
                        v.get("sessionId").and_then(|s| s.as_str()),
                    ) {
                        let started_at = v
                            .get("startedAt")
                            .and_then(|s| s.as_u64())
                            .unwrap_or(0);
                        map.insert(
                            pid as i32,
                            SessionFileInfo {
                                session_id: sid.to_string(),
                                started_at,
                            },
                        );
                    }
                }
            }
        }
    }
    map
}

/// Get tmux panes running claude.
/// Returns Vec<(pid, session_name, pane_cwd)>.
fn discover_claude_tmux_panes() -> Vec<(i32, String, String, String)> {
    let output = match std::process::Command::new("tmux")
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_pid}|||#{session_name}|||#{pane_current_command}|||#{pane_current_path}|||#{window_index}|||#{pane_index}",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return vec![],
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results = Vec::new();
    let sessions_dir = dirs::home_dir()
        .map(|h| h.join(".claude").join("sessions"))
        .unwrap_or_default();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(6, "|||").collect();
        if parts.len() < 6 {
            continue;
        }
        let pid: i32 = match parts[0].parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let session_name = parts[1];
        let command = parts[2];
        let pane_path = parts[3];
        let window_index = parts[4];
        let pane_index = parts[5];

        // Claude shows up as a version number (e.g. "2.1.76") or "claude" or "node".
        // On macOS, the npm-distributed binary's internal process name is "claude.exe"
        // (a bundler convention, not a Windows artifact), so tmux reports that instead.
        // If another binary name surfaces, consider switching to a `starts_with("claude")`
        // match as a general case.
        let is_claude = command
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
            || command == "claude"
            || command == "claude.exe"
            || command == "node";

        if is_claude {
            // pane_pid is the initial process — it may be claude itself (recon launch)
            // or a shell with claude as the foreground child (manual `claude` in a terminal).
            // Try the pane PID first, fall back to searching children.
            let claude_pid = if sessions_dir.join(format!("{pid}.json")).exists() {
                Some(pid)
            } else {
                find_claude_child_pid(pid)
            };
            if let Some(cpid) = claude_pid {
                let pane_target = format!("{session_name}:{window_index}.{pane_index}");
                results.push((cpid, session_name.to_string(), pane_target, pane_path.to_string()));
            }
        } else if command == "bash" || command == "sh" || command == "zsh" {
            if let Some(claude_pid) = find_claude_child_pid(pid) {
                let pane_target = format!("{session_name}:{window_index}.{pane_index}");
                results.push((claude_pid, session_name.to_string(), pane_target, pane_path.to_string()));
            }
        }
    }

    results
}

/// Check if a shell process has a claude child by looking for a child PID
/// that has a corresponding ~/.claude/sessions/{PID}.json file.
fn find_claude_child_pid(parent_pid: i32) -> Option<i32> {
    let sessions_dir = dirs::home_dir()?.join(".claude").join("sessions");
    let output = std::process::Command::new("pgrep")
        .args(["-P", &parent_pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<i32>().ok())
        .find(|pid| sessions_dir.join(format!("{pid}.json")).exists())
}

// ============================================================================
// Codex support
// ============================================================================
//
// Codex CLI stores each session as a rollout JSONL file under
// ~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl. Unlike Claude there is
// no {PID}.json mapping a live process to its session, so we link a live `codex`
// tmux pane to its rollout by matching the pane's working directory to the `cwd`
// recorded in the rollout's `session_meta` line, preferring the most recently
// modified match.

/// Parsed state from a Codex rollout file.
struct CodexInfo {
    input_tokens: u64,
    output_tokens: u64,
    model: Option<String>,
    context_window: Option<u64>,
    cwd: Option<String>,
    last_activity: Option<String>,
    started_at: u64,
    file_size: u64,
    /// Most recent task lifecycle event: Some(true)=task_started (a turn is in
    /// progress), Some(false)=task_complete (turn finished, awaiting the user),
    /// None=neither seen this parse (file unchanged or brand new).
    last_task_started: Option<bool>,
}

/// Discover live Codex sessions by matching `codex` tmux panes to rollout files.
fn discover_codex_sessions(prev_sessions: &HashMap<String, Session>) -> Vec<Session> {
    let panes = discover_codex_tmux_panes();
    if panes.is_empty() {
        // Fast path: do no filesystem work when no Codex pane is running.
        return Vec::new();
    }

    let rollouts = recent_codex_rollouts();
    let mut used: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut out = Vec::new();

    for (pid, tmux_session, pane_target, pane_cwd) in panes {
        let want = canonical_path(&pane_cwd);

        // Most-recently-modified rollout whose meta cwd matches this pane and
        // that no other pane has already claimed.
        let mut best: Option<&(PathBuf, String, std::time::SystemTime)> = None;
        for r in &rollouts {
            if used.contains(&r.0) || canonical_path(&r.1) != want {
                continue;
            }
            if best.map_or(true, |b| r.2 > b.2) {
                best = Some(r);
            }
        }

        let Some((path, meta_cwd, _)) = best else {
            // Live codex pane with no rollout yet (e.g. still at the startup
            // "trust this directory?" prompt). Show a New placeholder so the
            // pane is still visible, mirroring Claude's brand-new handling. The
            // rollout is written lazily on the first turn, so the only signal for
            // a pane parked at the trust prompt is the pane itself — scrape it so
            // that `› 1. Yes, …` menu surfaces as Input rather than New.
            let (project_name, relative_dir, branch) = git_project_info(&pane_cwd);
            let status = codex_pane_status(&pane_target).unwrap_or(SessionStatus::New);
            out.push(Session {
                session_id: format!("codex-tmux-{pane_target}"),
                project_name,
                branch,
                cwd: pane_cwd,
                relative_dir,
                tmux_session: Some(tmux_session),
                pane_target: Some(pane_target),
                model: None,
                total_input_tokens: 0,
                total_output_tokens: 0,
                status,
                pid: Some(pid),
                effort: None,
                last_activity: None,
                started_at: 0,
                jsonl_path: PathBuf::new(),
                last_file_size: 0,
                tags: HashMap::new(),
                agent_kind: AgentKind::Codex,
                context_window: None,
            });
            continue;
        };
        let path = path.clone();
        let meta_cwd = meta_cwd.clone();
        used.insert(path.clone());

        let session_id = codex_session_id(&path);
        let prev = prev_sessions.get(&session_id);
        let info = parse_codex_rollout(&path, prev);

        let cwd = info.cwd.clone().unwrap_or(meta_cwd);
        let (project_name, relative_dir, branch) = git_project_info(&cwd);
        let status = codex_status(&info, prev, Some(pane_target.as_str()));

        out.push(Session {
            session_id,
            project_name,
            branch,
            cwd,
            relative_dir,
            tmux_session: Some(tmux_session),
            pane_target: Some(pane_target),
            model: info.model,
            total_input_tokens: info.input_tokens,
            total_output_tokens: info.output_tokens,
            status,
            pid: Some(pid),
            effort: None,
            last_activity: info.last_activity,
            started_at: info.started_at,
            jsonl_path: path,
            last_file_size: info.file_size,
            tags: HashMap::new(),
            agent_kind: AgentKind::Codex,
            context_window: info.context_window,
        });
    }

    out
}

/// Canonicalize a path string for comparison, falling back to a trimmed copy.
fn canonical_path(p: &str) -> String {
    Path::new(p)
        .canonicalize()
        .map(|c| c.to_string_lossy().to_string())
        .unwrap_or_else(|_| p.trim_end_matches('/').to_string())
}

/// Session id for a rollout = the trailing UUID of its filename, prefixed with
/// "codex-" so it can't collide with a Claude session id in the cache.
fn codex_session_id(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    // rollout-2026-06-03T14-21-31-019e8f25-fb20-71a0-bd35-9dcaaa3a01c4
    // → the UUID is the last 5 dash-separated groups.
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() >= 5 {
        format!("codex-{}", parts[parts.len() - 5..].join("-"))
    } else {
        format!("codex-{stem}")
    }
}

/// Collect recent Codex rollout files as (path, meta_cwd, mtime), limited to
/// files modified within the last 24h so a single poll stays cheap.
fn recent_codex_rollouts() -> Vec<(PathBuf, String, std::time::SystemTime)> {
    let dir = match dirs::home_dir() {
        Some(h) => h.join(".codex").join("sessions"),
        None => return Vec::new(),
    };
    let cutoff = std::time::SystemTime::now().checked_sub(Duration::from_secs(24 * 3600));

    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    collect_rollout_files(&dir, cutoff, 0, &mut files);

    // Newest first, then cap to keep first-line parsing bounded.
    files.sort_by(|a, b| b.1.cmp(&a.1));
    files.truncate(64);

    files
        .into_iter()
        .filter_map(|(path, mtime)| codex_rollout_cwd(&path).map(|cwd| (path, cwd, mtime)))
        .collect()
}

/// Recursively gather rollout-*.jsonl files modified after `cutoff`.
fn collect_rollout_files(
    dir: &Path,
    cutoff: Option<std::time::SystemTime>,
    depth: usize,
    out: &mut Vec<(PathBuf, std::time::SystemTime)>,
) {
    if depth > 5 {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            collect_rollout_files(&path, cutoff, depth + 1, out);
            continue;
        }
        let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if let Some(cut) = cutoff {
            if mtime < cut {
                continue;
            }
        }
        out.push((path, mtime));
    }
}

/// Read the working directory recorded in a rollout's `session_meta` line.
fn codex_rollout_cwd(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    for _ in 0..8 {
        line.clear();
        match read_line_capped(&mut reader, &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if v.get("type").and_then(|t| t.as_str()) == Some("session_meta") {
                if let Some(cwd) = v
                    .get("payload")
                    .and_then(|p| p.get("cwd"))
                    .and_then(|c| c.as_str())
                {
                    return Some(cwd.to_string());
                }
            }
        }
    }
    None
}

/// Parse a Codex rollout file. Reuses cached values when the file hasn't grown
/// since the last poll (signalled by `last_task_started == None`).
fn parse_codex_rollout(path: &Path, prev: Option<&Session>) -> CodexInfo {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return CodexInfo {
                input_tokens: prev.map(|s| s.total_input_tokens).unwrap_or(0),
                output_tokens: prev.map(|s| s.total_output_tokens).unwrap_or(0),
                model: prev.and_then(|s| s.model.clone()),
                context_window: prev.and_then(|s| s.context_window),
                cwd: prev.map(|s| s.cwd.clone()),
                last_activity: prev.and_then(|s| s.last_activity.clone()),
                started_at: prev.map(|s| s.started_at).unwrap_or(0),
                file_size: 0,
                last_task_started: None,
            };
        }
    };

    let file_size = file.metadata().map(|m| m.len()).unwrap_or(0);

    // Unchanged since last poll → reuse cached values and let codex_status fall
    // back to the previous status.
    if let Some(p) = prev {
        if p.last_file_size == file_size && file_size > 0 {
            return CodexInfo {
                input_tokens: p.total_input_tokens,
                output_tokens: p.total_output_tokens,
                model: p.model.clone(),
                context_window: p.context_window,
                cwd: Some(p.cwd.clone()),
                last_activity: p.last_activity.clone(),
                started_at: p.started_at,
                file_size,
                last_task_started: None,
            };
        }
    }

    let mut reader = BufReader::new(file);
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut model = None;
    let mut context_window = None;
    let mut cwd = None;
    let mut last_activity = None;
    let mut started_at = 0u64;
    let mut last_task_started: Option<bool> = None;

    let mut line = String::new();
    loop {
        line.clear();
        match read_line_capped(&mut reader, &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if let Some(ts) = v.get("timestamp").and_then(|t| t.as_str()) {
            last_activity = Some(ts.to_string());
        }
        let payload = v.get("payload");

        match ty {
            "session_meta" => {
                if let Some(c) = payload.and_then(|p| p.get("cwd")).and_then(|c| c.as_str()) {
                    cwd = Some(c.to_string());
                }
            }
            "turn_context" => {
                if let Some(m) = payload.and_then(|p| p.get("model")).and_then(|m| m.as_str()) {
                    model = Some(m.to_string());
                }
            }
            "event_msg" => {
                let sub = payload
                    .and_then(|p| p.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                match sub {
                    "task_started" => {
                        last_task_started = Some(true);
                        if let Some(w) = payload
                            .and_then(|p| p.get("model_context_window"))
                            .and_then(|w| w.as_u64())
                        {
                            context_window = Some(w);
                        }
                        if started_at == 0 {
                            if let Some(s) = payload
                                .and_then(|p| p.get("started_at"))
                                .and_then(|s| s.as_u64())
                            {
                                started_at = s.saturating_mul(1000);
                            }
                        }
                    }
                    "task_complete" => last_task_started = Some(false),
                    "token_count" => {
                        if let Some(info) = payload.and_then(|p| p.get("info")) {
                            if let Some(w) =
                                info.get("model_context_window").and_then(|w| w.as_u64())
                            {
                                context_window = Some(w);
                            }
                            // last_token_usage = current context occupancy;
                            // total_token_usage = cumulative across turns.
                            let usage = info
                                .get("last_token_usage")
                                .or_else(|| info.get("total_token_usage"));
                            if let Some(u) = usage {
                                input_tokens = u
                                    .get("input_tokens")
                                    .and_then(|x| x.as_u64())
                                    .unwrap_or(input_tokens);
                                output_tokens = u
                                    .get("output_tokens")
                                    .and_then(|x| x.as_u64())
                                    .unwrap_or(output_tokens);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if model.is_none() {
        model = prev.and_then(|s| s.model.clone());
    }
    if context_window.is_none() {
        context_window = prev.and_then(|s| s.context_window);
    }

    CodexInfo {
        input_tokens,
        output_tokens,
        model,
        context_window,
        cwd,
        last_activity,
        started_at,
        file_size,
        last_task_started,
    }
}

/// Determine a Codex session's status from rollout events.
/// - Working: a turn is in progress (last task event is task_started) and recent
/// - Input:   the last turn completed and the session is waiting on the user
/// - Idle:    stale, or completed long ago
/// - New:     a fresh session with no turns or tokens yet
fn codex_status(
    info: &CodexInfo,
    prev: Option<&Session>,
    pane_target: Option<&str>,
) -> SessionStatus {
    // The pane scraper catches two cases the rollout can't: a mid-task
    // tool-approval prompt (Codex is blocked but writes no task_complete, so the
    // file logic reads Working) and a turn that just ended. When it returns a
    // decisive Working/Input it wins; otherwise fall back to the file heuristic.
    if let Some(target) = pane_target {
        if let Some(s) = codex_pane_status(target) {
            return s;
        }
    }

    let age = activity_age_secs(info.last_activity.as_deref());
    match info.last_task_started {
        Some(true) => {
            if age < 120 {
                SessionStatus::Working
            } else {
                SessionStatus::Idle
            }
        }
        Some(false) => {
            if age < 600 {
                SessionStatus::Input
            } else {
                SessionStatus::Idle
            }
        }
        // No new task events this parse (file unchanged, or brand new).
        None => {
            if let Some(p) = prev {
                p.status.clone()
            } else if info.input_tokens == 0 && info.output_tokens == 0 {
                SessionStatus::New
            } else {
                SessionStatus::Idle
            }
        }
    }
}

/// Scrape a Codex pane's TUI to detect states the rollout file can't express,
/// mirroring Claude's `pane_status()`. Returns `None` when no decisive marker is
/// present (idle composer, plain output) so the caller falls back to the
/// file-based heuristic.
///
/// Captured live from Codex v0.136.0; see docs/codex-support.md → "step 2".
fn codex_pane_status(pane_target: &str) -> Option<SessionStatus> {
    let output = std::process::Command::new("tmux")
        .args(["capture-pane", "-t", pane_target, "-p"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let content = String::from_utf8_lossy(&output.stdout);
    codex_status_from_pane(&content)
}

/// Pure marker scan over captured pane text (split out so it's unit-testable
/// without a live tmux server). Scans the last 10 non-empty lines bottom-up:
///   - Working: a line containing "esc to interrupt" (e.g. `• Working (1s • esc
///     to interrupt)`).
///   - Input: a selection menu — a line starting with `›` (U+203A) followed by a
///     digit and `.` (e.g. `› 1. Yes, continue`). This one widget covers both
///     the startup trust prompt and mid-task approval prompts.
///
/// The composer also starts with `›`, so the digit-then-`.` check distinguishes
/// a menu from typed text. A user typing a line that begins with "1." is a rare
/// false positive, the same theoretical gap Claude's `❯`-based scraper has.
fn codex_status_from_pane(content: &str) -> Option<SessionStatus> {
    let mut lines_checked = 0;
    for line in content.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Working takes priority: the turn-in-progress status line.
        if trimmed.contains("esc to interrupt") {
            return Some(SessionStatus::Working);
        }

        // Input: a `› N.` selection menu (trust prompt or approval prompt).
        if is_codex_menu_line(trimmed) {
            return Some(SessionStatus::Input);
        }

        lines_checked += 1;
        if lines_checked >= 10 {
            break;
        }
    }
    None
}

/// True if a trimmed line is a Codex selection-menu row: `›` (U+203A) followed
/// by one or more digits and then `.`, e.g. `› 1. Yes, continue`.
fn is_codex_menu_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('\u{203A}') else {
        return false;
    };
    let after = rest.trim_start();
    let digits = after.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && after[digits..].starts_with('.')
}

/// Seconds since an ISO-8601 timestamp; i64::MAX if missing/unparseable.
fn activity_age_secs(ts: Option<&str>) -> i64 {
    use chrono::{DateTime, Utc};
    match ts.and_then(|s| s.parse::<DateTime<Utc>>().ok()) {
        Some(dt) => (Utc::now() - dt).num_seconds().max(0),
        None => i64::MAX,
    }
}

/// Get tmux panes running codex. Returns Vec<(codex_pid, session_name, pane_target, pane_cwd)>.
///
/// Codex can sit several levels below a pane (commonly `shell -> node wrapper ->
/// codex`), and `pane_current_command` often reports `node` rather than `codex`.
/// Scanning *down* from each pane is fragile to both. Instead we start from the
/// actual `codex` processes and walk *up* the parent chain until we reach a tmux
/// pane's leader PID — robust to nesting depth and to the foreground command.
fn discover_codex_tmux_panes() -> Vec<(i32, String, String, String)> {
    let codex = codex_pids();
    if codex.is_empty() {
        return Vec::new();
    }
    let panes = tmux_pane_map();
    if panes.is_empty() {
        return Vec::new();
    }

    let mut results = Vec::new();
    let mut seen_targets: std::collections::HashSet<String> = std::collections::HashSet::new();
    for codex_pid in codex {
        let mut pid = codex_pid;
        for _ in 0..16 {
            if let Some((session, target, cwd)) = panes.get(&pid) {
                // One entry per pane (guards against the chain re-entering the map).
                if seen_targets.insert(target.clone()) {
                    results.push((codex_pid, session.clone(), target.clone(), cwd.clone()));
                }
                break;
            }
            match parent_pid(pid) {
                Some(ppid) if ppid > 1 && ppid != pid => pid = ppid,
                _ => break,
            }
        }
    }

    results
}

/// pane leader PID -> (session_name, pane_target, pane_cwd) for every tmux pane.
fn tmux_pane_map() -> HashMap<i32, (String, String, String)> {
    let output = match std::process::Command::new("tmux")
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_pid}|||#{session_name}|||#{pane_current_path}|||#{window_index}|||#{pane_index}",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return HashMap::new(),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut map = HashMap::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(5, "|||").collect();
        if parts.len() < 5 {
            continue;
        }
        let pid: i32 = match parts[0].parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let target = format!("{}:{}.{}", parts[1], parts[3], parts[4]);
        map.insert(pid, (parts[1].to_string(), target, parts[2].to_string()));
    }
    map
}

/// All running `codex` process PIDs (the native binary).
fn codex_pids() -> Vec<i32> {
    let output = match std::process::Command::new("pgrep").args(["-x", "codex"]).output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<i32>().ok())
        .collect()
}

/// Parent PID of a process via `ps` (cross-platform).
fn parent_pid(pid: i32) -> Option<i32> {
    let output = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse::<i32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    #[test]
    fn read_line_capped_normal() {
        let data = b"hello\nworld\n";
        let mut reader = BufReader::new(Cursor::new(data));
        let mut buf = String::new();

        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(buf, "hello\n");

        buf.clear();
        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(buf, "world\n");

        buf.clear();
        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert_eq!(n, 0); // EOF
    }

    #[test]
    fn read_line_capped_no_trailing_newline() {
        let data = b"no newline";
        let mut reader = BufReader::new(Cursor::new(data));
        let mut buf = String::new();

        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(buf, "no newline");
    }

    #[test]
    fn read_line_capped_empty() {
        let data = b"";
        let mut reader = BufReader::new(Cursor::new(data));
        let mut buf = String::new();

        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert_eq!(n, 0);
        assert!(buf.is_empty());
    }

    #[test]
    fn read_line_capped_overlong_discarded() {
        // Create a line that exceeds MAX_LINE_BYTES, followed by a normal line
        let mut data = vec![b'x'; MAX_LINE_BYTES + 100];
        data.push(b'\n');
        data.extend_from_slice(b"ok\n");

        let mut reader = BufReader::new(Cursor::new(data));
        let mut buf = String::new();

        // First line is overlong — should be discarded
        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert!(n > 0); // consumed bytes, not EOF
        assert!(buf.is_empty()); // but buf is empty

        // Second line should read normally
        buf.clear();
        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert!(n > 0);
        assert_eq!(buf, "ok\n");
    }

    #[test]
    fn read_line_capped_overflow_clears_stale_buf() {
        let mut data = vec![b'x'; MAX_LINE_BYTES + 100];
        data.push(b'\n');

        let mut reader = BufReader::new(Cursor::new(data));
        let mut buf = String::from("stale data");

        let n = read_line_capped(&mut reader, &mut buf).unwrap();
        assert!(n > 0);
        assert!(buf.is_empty()); // stale data cleared
    }

    #[test]
    fn validate_cwd_rejects_relative() {
        assert!(!validate_cwd("relative/path"));
    }

    #[test]
    fn validate_cwd_rejects_nonexistent() {
        assert!(!validate_cwd("/nonexistent/path/that/does/not/exist"));
    }

    #[test]
    fn validate_cwd_accepts_real_dir() {
        assert!(validate_cwd("/tmp"));
    }

    #[test]
    fn codex_session_id_extracts_uuid() {
        let p = Path::new(
            "/x/rollout-2026-06-03T14-21-31-019e8f25-fb20-71a0-bd35-9dcaaa3a01c4.jsonl",
        );
        assert_eq!(
            codex_session_id(p),
            "codex-019e8f25-fb20-71a0-bd35-9dcaaa3a01c4"
        );
    }

    #[test]
    fn parse_codex_rollout_extracts_fields_and_status() {
        let now = chrono::Utc::now().to_rfc3339();
        let lines = [
            serde_json::json!({"timestamp": now, "type":"session_meta",
                "payload":{"id":"x","cwd":"/tmp/foo"}}),
            serde_json::json!({"timestamp": now, "type":"turn_context",
                "payload":{"model":"gpt-5.5"}}),
            serde_json::json!({"timestamp": now, "type":"event_msg",
                "payload":{"type":"task_started","model_context_window":258400u64,
                "started_at":1780518109u64}}),
            serde_json::json!({"timestamp": now, "type":"event_msg",
                "payload":{"type":"token_count","info":{"model_context_window":258400u64,
                "last_token_usage":{"input_tokens":25194u64,"output_tokens":429u64}}}}),
            serde_json::json!({"timestamp": now, "type":"event_msg",
                "payload":{"type":"task_complete"}}),
        ];
        let content: String = lines.iter().map(|l| format!("{l}\n")).collect();

        let dir = std::env::temp_dir().join(format!("recon-codex-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(
            "rollout-2026-06-03T14-21-31-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
        );
        fs::write(&path, content).unwrap();

        let info = parse_codex_rollout(&path, None);
        assert_eq!(info.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(info.context_window, Some(258400));
        assert_eq!(info.input_tokens, 25194);
        assert_eq!(info.output_tokens, 429);
        assert_eq!(info.cwd.as_deref(), Some("/tmp/foo"));
        assert_eq!(info.last_task_started, Some(false));

        // session_meta cwd is readable for pane→rollout linking.
        assert_eq!(codex_rollout_cwd(&path).as_deref(), Some("/tmp/foo"));

        // Last event is a fresh task_complete → awaiting the user → Input.
        assert_eq!(codex_status(&info, None, None), SessionStatus::Input);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_status_working_while_turn_in_progress() {
        let now = chrono::Utc::now().to_rfc3339();
        let info = CodexInfo {
            input_tokens: 100,
            output_tokens: 10,
            model: Some("gpt-5.5".into()),
            context_window: Some(258400),
            cwd: Some("/tmp/foo".into()),
            last_activity: Some(now),
            started_at: 0,
            file_size: 1,
            last_task_started: Some(true),
        };
        assert_eq!(codex_status(&info, None, None), SessionStatus::Working);
    }

    #[test]
    fn codex_pane_working_marker() {
        let pane = "\
• Ran ls -la
  └ total 8
• Working (1s • esc to interrupt)";
        assert_eq!(
            codex_status_from_pane(pane),
            Some(SessionStatus::Working)
        );
    }

    #[test]
    fn codex_pane_selection_menu_is_input() {
        // Covers both the startup trust prompt and mid-task approval prompts.
        let pane = "\
Allow Codex to run `rm foo`?
› 1. Yes, continue
  2. No, stop
Press enter to continue";
        assert_eq!(codex_status_from_pane(pane), Some(SessionStatus::Input));
    }

    #[test]
    fn codex_pane_composer_is_none() {
        // Idle composer also starts with `›` but has no digit-then-`.`, so it
        // must NOT be read as a menu — the caller falls back to the file logic.
        let pane = "\
• Done.
› Implement {feature}
gpt-5.5 xhigh · /tmp/foo";
        assert_eq!(codex_status_from_pane(pane), None);
    }

    #[test]
    fn codex_pane_working_wins_over_menu() {
        // If both appear in the window, the in-progress turn takes priority.
        let pane = "\
› 1. Yes, continue
• Working (3s • esc to interrupt)";
        assert_eq!(
            codex_status_from_pane(pane),
            Some(SessionStatus::Working)
        );
    }

    #[test]
    fn codex_menu_line_detection() {
        assert!(is_codex_menu_line("\u{203A} 1. Yes, continue"));
        assert!(is_codex_menu_line("\u{203A}2. No")); // no space after ›
        assert!(!is_codex_menu_line("\u{203A} Implement a feature")); // composer
        assert!(!is_codex_menu_line("\u{203A} 1 no dot")); // digit without '.'
        assert!(!is_codex_menu_line("2. not a menu")); // missing › marker
    }
}

