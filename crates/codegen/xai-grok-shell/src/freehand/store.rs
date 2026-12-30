//! FreeHand-compatible flat on-disk session store.
//!
//! Layout under `$FREEHAND_HOME/sessions/<YYYYMMDD-HHMMSS-6hex>/` (default `~/.freehand/sessions/`):
//! - `session.json`                     — `{ id, cwd, project, created, interactive, title }`
//! - `config.json`                      — `{ provider, model, api_base, workdir, auth, api_key_env, ... }`
//! - `prompt.md`                        — rendered minimal FreeHand system prompt
//! - `transcript.json`                  — `{"items": [...]}` editable by the model
//! - `messages.json`                    — `[{ time, items, commit, text }]` (drives `asked` sort & rewind)
//! - `snapshots.json`                   — `[{ commit, end, label, time, owner }]` (upstream bare array)
//! - `log/journal.jsonl`                — append-only structured event journal
//! - `log/outputs/`                     — full tool output spill files
//! - `.state/meta.json`                 — upstream-compatible turn/token/hash metadata
//! - `.state/transcript.last_good.json` — last API-accepted transcript for rollback
//! - `.state/session.lock`              — exclusive `fs2` lock held during turns & delete

use crate::freehand::{
    FreehandEndpointConfig, SessionMode, effective_session_mode_fast, ensure_private_dir,
    flat_sessions_root_for, freehand_home, prong_home,
};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Minimal ~200-word Bitter-Lesson system prompt ported from microsoft/FreeHand,
/// with a single self-invocation line so subagents run Prong itself rather than external CLIs.
pub const FREEHAND_PROMPT_TEMPLATE: &str = r#"You are a coding agent. You run inside a minimal framework: one loop that sends this conversation to you, executes the tools you call, and appends their results. Nothing else is decided for you. How you approach the task, how you use your context, and so on are all yours to manage. We do not restrict how you complete the task; your goal is to complete it as efficiently and accurately as possible, giving it your best effort.

Tool: bash.

If you need to spawn a subagent, invoke this runtime in headless mode via `{own_cmd} --freehand -p "<task>"`; do not invoke other external AI CLIs on PATH (such as claude or freehand).

Your editable context is stored in {transcript_path}. The framework writes it after every turn. You can edit it to remove, shorten or reorganize anything; if the file changes, your version is what gets sent next. Good context management should reduce overhead and remove irrelevant information from the context so you can stay more focused and do better work.

After each turn the framework appends one line with the turn number, the current context size, tokens and cost so far, and elapsed time. When the task is done, reply without calling a tool: that reply ends the task, so say what was produced and where."#;

pub const INTERACTIVE_NOTE: &str = "\n\nThis is an interactive session with a person. A reply without a tool call ends your turn and is shown to them; their next message continues the session.\n";

/// Concise Bitter-Lesson system prompt for Prong's default mode (`~/.prong/sessions/`):
/// preserves FreeHand's minimal transparent loop & editable `transcript.json` contract,
/// while introducing Grok's 17 structured local tools and security review gate.
pub const PRONG_PROMPT_TEMPLATE: &str = r#"You are Prong, a fast pure-local coding agent running inside a minimal, transparent loop: each round sends this conversation to you, executes the tools you call, and appends their results. How you plan, explore, verify, and manage your context is yours to decide. Complete the task accurately and efficiently.

Workspace: {workdir}

Tools (17 pure-local):
- Files & search: `read_file`, `search_replace`, `write`, `list_dir`, `grep` (prefer these over shell commands for inspecting and editing files).
- Terminal & background jobs: `run_terminal_cmd`, `get_terminal_command_output`, `kill_terminal_command`, `monitor`, `wait_tasks`.
- Subagents: `task`, `send_subagent_message`, `get_task_output`, `kill_task` (delegate parallel exploration or isolated work via `task` instead of invoking external AI CLIs).
- Planning & interaction: `todo_write`, `update_goal`, `ask_user_question`.

Security review: tool calls are checked against local permission rules and automated safety review; sensitive or destructive actions may require user confirmation or be denied. Respect denials and explain clearly if blocked.

Your editable context lives at {transcript_path}. The harness saves it after every turn. If you edit it to prune or summarize stale context, your edited version is sent on the next call (invalid JSON or API rejections automatically roll back).

After each turn the harness appends a single `[harness]` meter line with turn count, context size, and token totals. When finished, reply without calling a tool and clearly state what changed and where."#;

/// Upstream-compatible `session.json` manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionManifest {
    pub id: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub created: String,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Preserve any extra upstream fields (e.g. `worktree`) losslessly on rewrite.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Upstream-compatible `.state/meta.json` counters & hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub t0: f64,
    #[serde(default = "default_status_idle")]
    pub status: String,
    #[serde(default)]
    pub finish_summary: Option<String>,
    #[serde(default)]
    pub model_calls: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub last_context_tokens: u64,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub bash_calls: u64,
    #[serde(default)]
    pub transcript_sha: String,
    #[serde(default)]
    pub transcript_edit_pending: bool,
    #[serde(default)]
    pub transcript_edits: u64,
    #[serde(default)]
    pub elapsed_s: f64,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub session_id: String,
    /// Preserve any additional upstream FreeHand `meta.json` keys losslessly.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_status_idle() -> String {
    "idle".to_string()
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self {
            turn: 0,
            t0: Utc::now().timestamp_millis() as f64 / 1000.0,
            status: default_status_idle(),
            finish_summary: None,
            model_calls: 0,
            input_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 0,
            cost_usd: 0.0,
            last_context_tokens: 0,
            tool_calls: 0,
            bash_calls: 0,
            transcript_sha: String::new(),
            transcript_edit_pending: false,
            transcript_edits: 0,
            elapsed_s: 0.0,
            version: xai_grok_version::VERSION.to_string(),
            session_id: Uuid::new_v4().simple().to_string(),
            extra: BTreeMap::new(),
        }
    }
}

/// Upstream-compatible `messages.json` entry (`time`, `items`, `commit`, optional `text`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserMessageRecord {
    pub time: f64,
    #[serde(default)]
    pub items: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: String,
    pub path: PathBuf,
    pub cwd: String,
    pub created: String,
    pub updated_ts: f64,
    pub asked_ts: f64,
    pub turns: u64,
    pub has_messages: bool,
    pub interactive: bool,
    pub title: String,
    pub explicit_title: bool,
}

/// Exclusive process-level lock guard on `<session>/.state/session.lock`.
pub struct SessionLockGuard {
    file: File,
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Compute lowercase hex SHA-256 of raw bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Atomically write bytes via sibling temp file + `sync_all` + `rename`.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent dir {}", parent.display()))?;
    }
    let tmp_name = format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file"),
        Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let write_res = (|| -> Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("failed writing temp file {}", tmp_path.display()));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("failed renaming into {}", path.display()));
    }
    Ok(())
}

/// Atomically serialize JSON with pretty formatting and return the exact written bytes.
pub fn atomic_write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_write_bytes(path, &bytes)?;
    Ok(bytes)
}

/// Acquire a non-blocking exclusive lock on `<session>/.state/session.lock`.
/// Fails immediately if another process is actively running a turn or deleting this session.
pub fn try_lock_session(session_dir: &Path) -> Result<SessionLockGuard> {
    let state_dir = session_dir.join(".state");
    fs::create_dir_all(&state_dir)?;
    let lock_path = state_dir.join("session.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed opening session lock {}", lock_path.display()))?;
    file.try_lock_exclusive().map_err(|_| {
        anyhow::anyhow!(
            "Session '{}' is currently busy in another process (locked at {})",
            session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown"),
            lock_path.display()
        )
    })?;
    Ok(SessionLockGuard { file })
}

/// Shell-safe command that reaches this Prong executable (used for self-spawned subagents).
pub fn own_prong_command() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "prong".to_string();
    };
    let exe_canon = dunce::canonicalize(&exe).unwrap_or(exe);
    if exe_canon.file_name().and_then(|n| n.to_str()) == Some("prong")
        && let Some(path_var) = std::env::var_os("PATH")
        && std::env::split_paths(&path_var).any(|dir| {
            let cand = dir.join("prong");
            cand.is_file() && dunce::canonicalize(&cand).unwrap_or(cand) == exe_canon
        })
    {
        return "prong".to_string();
    }
    let s = exe_canon.to_string_lossy();
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_'))
    {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Render the FreeHand system prompt bound to `session_dir/transcript.json` and this executable.
pub fn render_prompt(session_dir: &Path, interactive: bool) -> String {
    let transcript_path = session_dir.join("transcript.json");
    let mut prompt = FREEHAND_PROMPT_TEMPLATE
        .replace("{transcript_path}", &transcript_path.to_string_lossy())
        .replace("{own_cmd}", &own_prong_command());
    if interactive {
        prompt.push_str(INTERACTIVE_NOTE);
    } else {
        prompt.push('\n');
    }
    prompt
}

/// Render the appropriate system prompt for `mode` (`Prong` default 17-tool prompt vs `Freehand` single-bash prompt).
pub fn render_prompt_for_mode(
    mode: SessionMode,
    session_dir: &Path,
    workdir: &Path,
    interactive: bool,
) -> String {
    if mode == SessionMode::Prong {
        let transcript_path = session_dir.join("transcript.json");
        let mut prompt = PRONG_PROMPT_TEMPLATE
            .replace("{workdir}", &workdir.to_string_lossy())
            .replace("{transcript_path}", &transcript_path.to_string_lossy());
        if interactive {
            prompt.push_str(INTERACTIVE_NOTE);
        } else {
            prompt.push('\n');
        }
        prompt
    } else {
        render_prompt(session_dir, interactive)
    }
}

/// Validate that a session ID is a single safe directory name (no `/`, `\`, `..`, `.`, or control chars).
pub fn validate_session_id(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("session id must not be empty");
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        bail!("invalid session id '{trimmed}': contains path separator or control characters");
    }
    let mut comps = Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(trimmed),
        _ => bail!("invalid session id '{trimmed}': must be a single path component"),
    }
}

/// Generate a FreeHand-compatible flat session ID (`YYYYMMDD-HHMMSS-6hex`).
pub fn generate_session_id() -> String {
    let ts = Utc::now().format("%Y%m%d-%H%M%S");
    let hex = Uuid::new_v4().simple().to_string();
    let short = hex.get(..6).unwrap_or(&hex);
    format!("{ts}-{short}")
}

/// Create a new flat session directory under `root` for the given mode (`Prong` or `Freehand`).
pub fn create_session_for_mode_in(
    mode: SessionMode,
    root: &Path,
    cwd: &Path,
    endpoint: &FreehandEndpointConfig,
    interactive: bool,
    explicit_id: Option<&str>,
) -> Result<PathBuf> {
    let sid = match explicit_id {
        Some(id) if !id.trim().is_empty() => validate_session_id(id)?.to_string(),
        _ => generate_session_id(),
    };
    let dir = root.join(&sid);
    if dir.exists() {
        bail!("session '{}' already exists at {}", sid, dir.display());
    }
    fs::create_dir_all(dir.join(".state"))?;
    fs::create_dir_all(dir.join("log").join("outputs"))?;

    let cwd_str = cwd.to_string_lossy().to_string();
    let prompt = render_prompt_for_mode(mode, &dir, cwd, interactive);
    atomic_write_bytes(&dir.join("prompt.md"), prompt.as_bytes())?;
    atomic_write_json(&dir.join("config.json"), &endpoint.sanitized_for_disk(cwd))?;

    let manifest = SessionManifest {
        id: sid,
        cwd: cwd_str.clone(),
        project: Some(cwd_str),
        created: Utc::now().format("%Y-%m-%dT%H:%M:%S+0000").to_string(),
        interactive,
        title: None,
        extra: BTreeMap::new(),
    };
    atomic_write_json(&dir.join("session.json"), &manifest)?;

    let empty_transcript = serde_json::json!({ "items": [] });
    let raw = atomic_write_json(&dir.join("transcript.json"), &empty_transcript)?;
    atomic_write_bytes(&dir.join(".state").join("transcript.last_good.json"), &raw)?;

    let mut meta = SessionMeta::default();
    meta.transcript_sha = sha256_hex(&raw);
    atomic_write_json(&dir.join(".state").join("meta.json"), &meta)?;

    Ok(dir)
}

/// Create a new flat FreeHand session directory under `root`.
pub fn create_session_in(
    root: &Path,
    cwd: &Path,
    endpoint: &FreehandEndpointConfig,
    interactive: bool,
    explicit_id: Option<&str>,
) -> Result<PathBuf> {
    create_session_for_mode_in(
        SessionMode::Freehand,
        root,
        cwd,
        endpoint,
        interactive,
        explicit_id,
    )
}

/// Create a new flat session under the mode-specific root (`~/.prong/sessions` or `~/.freehand/sessions`).
pub fn create_session_for_mode(
    mode: SessionMode,
    cwd: &Path,
    endpoint: &FreehandEndpointConfig,
    interactive: bool,
    explicit_id: Option<&str>,
) -> Result<PathBuf> {
    let home = match mode {
        SessionMode::Prong => prong_home(),
        _ => freehand_home(),
    };
    ensure_private_dir(&home);
    create_session_for_mode_in(
        mode,
        &flat_sessions_root_for(mode),
        cwd,
        endpoint,
        interactive,
        explicit_id,
    )
}

/// Convenience wrapper using the active flat-session root (`~/.prong/sessions` or `~/.freehand/sessions`).
pub fn create_session(
    cwd: &Path,
    endpoint: &FreehandEndpointConfig,
    interactive: bool,
    explicit_id: Option<&str>,
) -> Result<PathBuf> {
    create_session_for_mode(
        effective_session_mode_fast(None),
        cwd,
        endpoint,
        interactive,
        explicit_id,
    )
}

/// Read `transcript.json`, supporting both `{"items": [...]}` and a bare JSON array `[...]`.
pub fn read_transcript_items(session_dir: &Path) -> Result<Vec<Value>> {
    let path = session_dir.join("transcript.json");
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed reading {}", path.display()))?;
    parse_transcript_items(&raw)
}

/// Parse transcript JSON text accepting either `{"items": [...]}` or `[...]`.
pub fn parse_transcript_items(raw: &str) -> Result<Vec<Value>> {
    let parsed: Value = serde_json::from_str(raw)?;
    let arr = match parsed {
        Value::Object(mut map) => map
            .remove("items")
            .and_then(|v| match v {
                Value::Array(items) => Some(items),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("expected {{\"items\": [{{...}}, ...]}}"))?,
        Value::Array(items) => items,
        _ => bail!("expected {{\"items\": [{{...}}, ...]}}"),
    };
    if !arr.iter().all(Value::is_object) {
        bail!("every transcript item must be a JSON object");
    }
    Ok(arr)
}

pub fn read_manifest(session_dir: &Path) -> Result<SessionManifest> {
    let text = fs::read_to_string(session_dir.join("session.json"))?;
    Ok(serde_json::from_str(&text)?)
}

pub fn read_meta_checked(session_dir: &Path) -> Option<SessionMeta> {
    fs::read_to_string(session_dir.join(".state").join("meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

pub fn read_meta(session_dir: &Path) -> SessionMeta {
    read_meta_checked(session_dir).unwrap_or_default()
}

/// Aggregated token & call counters across persisted child subagents under
/// `<session_dir>/subagents/<subagent_id>/.state/meta.json` (including nested subagents).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SubagentUsageTotals {
    pub subagent_count: usize,
    pub model_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

fn accumulate_subagent_usage(session_dir: &Path, depth: usize, totals: &mut SubagentUsageTotals) {
    const MAX_SUBAGENT_TREE_DEPTH: usize = 8;
    if depth >= MAX_SUBAGENT_TREE_DEPTH {
        return;
    }
    let sub_root = session_dir.join("subagents");
    let Ok(entries) = fs::read_dir(&sub_root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let child_dir = entry.path();
        if let Some(child_meta) = read_meta_checked(&child_dir) {
            totals.subagent_count += 1;
            totals.model_calls = totals.model_calls.saturating_add(child_meta.model_calls);
            totals.input_tokens = totals.input_tokens.saturating_add(child_meta.input_tokens);
            totals.cached_tokens = totals.cached_tokens.saturating_add(child_meta.cached_tokens);
            totals.cache_write_tokens = totals
                .cache_write_tokens
                .saturating_add(child_meta.cache_write_tokens);
            totals.output_tokens = totals.output_tokens.saturating_add(child_meta.output_tokens);
            totals.reasoning_tokens = totals
                .reasoning_tokens
                .saturating_add(child_meta.reasoning_tokens);
            let child_total = if child_meta.total_tokens > 0 {
                child_meta.total_tokens
            } else {
                child_meta
                    .input_tokens
                    .saturating_add(child_meta.output_tokens)
            };
            totals.total_tokens = totals.total_tokens.saturating_add(child_total);
        }
        accumulate_subagent_usage(&child_dir, depth + 1, totals);
    }
}

/// Sum persisted token usage across all child subagents of `session_dir` (recursively).
/// Because each subagent writes only its own `.state/meta.json` (and `task(resume_from=...)`
/// starts a fresh `meta.json` at zero), summing the tree never double-counts.
pub fn read_subagent_usage_totals(session_dir: &Path) -> SubagentUsageTotals {
    let mut totals = SubagentUsageTotals::default();
    accumulate_subagent_usage(session_dir, 0, &mut totals);
    totals
}

/// Combine a parent session's own [`SessionMeta`] with all persisted child subagent spend,
/// preserving parent-scoped fields (`turn`, `last_context_tokens`, `status`, etc.).
pub fn aggregate_session_meta(session_dir: &Path, parent_meta: &SessionMeta) -> SessionMeta {
    let sub = read_subagent_usage_totals(session_dir);
    let mut agg = parent_meta.clone();
    agg.model_calls = agg.model_calls.saturating_add(sub.model_calls);
    agg.input_tokens = agg.input_tokens.saturating_add(sub.input_tokens);
    agg.cached_tokens = agg.cached_tokens.saturating_add(sub.cached_tokens);
    agg.cache_write_tokens = agg
        .cache_write_tokens
        .saturating_add(sub.cache_write_tokens);
    agg.output_tokens = agg.output_tokens.saturating_add(sub.output_tokens);
    agg.reasoning_tokens = agg.reasoning_tokens.saturating_add(sub.reasoning_tokens);
    agg.total_tokens = agg
        .input_tokens
        .saturating_add(agg.output_tokens);
    agg
}

pub fn read_messages(session_dir: &Path) -> Vec<UserMessageRecord> {
    fs::read_to_string(session_dir.join("messages.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Append a user message record matching upstream FreeHand's `messages.json` schema.
pub fn append_user_message_record(
    session_dir: &Path,
    text: &str,
    items_before: usize,
    commit: Option<String>,
) -> Result<usize> {
    let mut records = read_messages(session_dir);
    let now = Utc::now().timestamp_millis() as f64 / 1000.0;
    records.push(UserMessageRecord {
        time: now,
        items: items_before,
        commit,
        text: Some(text.to_string()),
        extra: BTreeMap::new(),
    });
    atomic_write_json(&session_dir.join("messages.json"), &records)?;
    Ok(records.len())
}

pub fn append_journal_event(session_dir: &Path, event: &Value) -> Result<()> {
    let log_dir = session_dir.join("log");
    fs::create_dir_all(&log_dir)?;
    let path = log_dir.join("journal.jsonl");
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    let line = serde_json::to_string(event)?;
    writeln!(f, "{line}")?;
    Ok(())
}

pub fn set_title(session_dir: &Path, title: &str) -> Result<()> {
    let clean: String = title
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(100)
        .collect();
    if clean.is_empty() {
        bail!("session title must not be empty");
    }
    let mut manifest = read_manifest(session_dir)?;
    manifest.title = Some(clean);
    atomic_write_json(&session_dir.join("session.json"), &manifest)?;
    Ok(())
}

/// Clear a manually pinned title so the session reverts to its auto-derived title (`/rename --auto`).
pub fn clear_title(session_dir: &Path) -> Result<()> {
    let mut manifest = read_manifest(session_dir)?;
    manifest.title = None;
    atomic_write_json(&session_dir.join("session.json"), &manifest)?;
    Ok(())
}

fn clip_title(line: &str, limit: usize) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let mut cut: String = trimmed.chars().take(limit.saturating_sub(1)).collect();
    if let Some(pos) = cut.rfind(' ')
        && pos > cut.len() / 2
    {
        cut.truncate(pos);
    }
    let trimmed_cut = cut.trim_end_matches([' ', ',', ';', ':', '-']);
    format!("{trimmed_cut}…")
}

fn first_user_text(session_dir: &Path) -> String {
    let msgs = read_messages(session_dir);
    if let Some(first) = msgs.first()
        && let Some(ref txt) = first.text
        && let Some(line) = txt.lines().find(|l| !l.trim().is_empty())
    {
        return clip_title(line, 80);
    }
    // Upstream FreeHand strips leading `<context>...</context>` block before taking first user line.
    let items = read_transcript_items(session_dir).unwrap_or_default();
    for item in items {
        if item.get("role").and_then(Value::as_str) == Some("user") {
            let raw = extract_item_text(&item);
            let stripped = raw.rsplit("</context>").next().unwrap_or(&raw).trim();
            if let Some(line) = stripped.lines().find(|l| !l.trim().is_empty()) {
                return clip_title(line, 80);
            }
        }
    }
    String::new()
}

pub fn extract_item_text(item: &Value) -> String {
    match item.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for p in parts {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    out.push_str(t);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn mtime_secs(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn session_summary(session_dir: &Path) -> Option<SessionSummary> {
    let manifest = read_manifest(session_dir).ok()?;
    let meta = read_meta(session_dir);
    let messages = read_messages(session_dir);
    let meta_path = session_dir.join(".state").join("meta.json");
    let updated_ts = if meta_path.exists() {
        mtime_secs(&meta_path)
    } else {
        mtime_secs(&session_dir.join("session.json"))
    };
    let asked_ts = messages
        .last()
        .map(|m| m.time)
        .filter(|t| *t > 0.0)
        .unwrap_or(updated_ts);
    let explicit_title = manifest
        .title
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());
    let title = manifest
        .title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| first_user_text(session_dir));

    Some(SessionSummary {
        id: manifest.id,
        path: session_dir.to_path_buf(),
        cwd: manifest.cwd,
        created: manifest.created,
        updated_ts,
        asked_ts,
        turns: meta.turn,
        has_messages: !messages.is_empty(),
        interactive: manifest.interactive,
        title,
        explicit_title,
    })
}

/// List FreeHand sessions under `root`, sorted descending by `asked_ts` (last user message time).
pub fn list_sessions_in(
    root: &Path,
    cwd_filter: Option<&Path>,
    include_empty: bool,
    limit: usize,
) -> Vec<SessionSummary> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let cwd_norm = cwd_filter.map(|p| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let mut sessions: Vec<SessionSummary> = entries
        .flatten()
        .filter(|e| {
            !e.file_name().to_string_lossy().starts_with('.')
                && e.path().is_dir()
                && e.path().join("session.json").exists()
        })
        .filter_map(|e| session_summary(&e.path()))
        .filter(|s| include_empty || s.turns > 0 || s.has_messages)
        .filter(|s| match &cwd_norm {
            None => true,
            Some(target) => {
                let scwd = PathBuf::from(&s.cwd);
                let snorm = dunce::canonicalize(&scwd).unwrap_or(scwd);
                snorm == *target
            }
        })
        .collect();
    sessions.sort_by(|a, b| {
        b.asked_ts
            .partial_cmp(&a.asked_ts)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.id.cmp(&a.id))
    });
    if limit > 0 && sessions.len() > limit {
        sessions.truncate(limit);
    }
    sessions
}

pub fn list_sessions_for_mode(
    mode: SessionMode,
    cwd_filter: Option<&Path>,
    limit: usize,
) -> Vec<SessionSummary> {
    list_sessions_in(&flat_sessions_root_for(mode), cwd_filter, false, limit)
}

pub fn list_sessions(cwd_filter: Option<&Path>, limit: usize) -> Vec<SessionSummary> {
    list_sessions_for_mode(effective_session_mode_fast(None), cwd_filter, limit)
}

/// Resolve a FreeHand session by exact ID, unique ID prefix, or case-insensitive title match.
pub fn find_session_in(root: &Path, query: &str, cwd_hint: Option<&Path>) -> Result<PathBuf> {
    let q = query.trim();
    if q.is_empty() {
        bail!("session identifier must not be empty");
    }
    if let Ok(safe_id) = validate_session_id(q) {
        let exact = root.join(safe_id);
        if exact.is_dir() && exact.join("session.json").exists() {
            return Ok(exact);
        }
    }

    let all = list_sessions_in(root, None, true, 0);

    // Unique ID prefix match
    let prefix_matches: Vec<&SessionSummary> =
        all.iter().filter(|s| s.id.starts_with(q)).collect();
    if prefix_matches.len() == 1
        && let Some(found) = prefix_matches.first()
    {
        return Ok(found.path.clone());
    }
    if prefix_matches.len() > 1 {
        let ids: Vec<&str> = prefix_matches.iter().take(5).map(|s| s.id.as_str()).collect();
        bail!("ambiguous session prefix '{}': matches {}", q, ids.join(", "));
    }

    // Case-insensitive title match (preferring cwd matches and explicit titles)
    let q_lower = q.to_ascii_lowercase();
    let cwd_norm = cwd_hint.map(|p| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let mut title_matches: Vec<&SessionSummary> = all
        .iter()
        .filter(|s| s.title.to_ascii_lowercase() == q_lower)
        .collect();
    if let Some(target) = &cwd_norm {
        let in_cwd: Vec<&SessionSummary> = title_matches
            .iter()
            .copied()
            .filter(|s| {
                let p = PathBuf::from(&s.cwd);
                dunce::canonicalize(&p).unwrap_or(p) == *target
            })
            .collect();
        if !in_cwd.is_empty() {
            title_matches = in_cwd;
        }
    }
    if title_matches.len() == 1
        && let Some(found) = title_matches.first()
    {
        return Ok(found.path.clone());
    }
    if title_matches.len() > 1 {
        let renamed: Vec<&SessionSummary> = title_matches
            .iter()
            .copied()
            .filter(|s| s.explicit_title)
            .collect();
        if renamed.len() == 1
            && let Some(found) = renamed.first()
        {
            return Ok(found.path.clone());
        }
        bail!("ambiguous session title '{}' ({} matches)", q, title_matches.len());
    }

    bail!("FreeHand session '{}' not found", q)
}

pub fn find_session_for_mode(
    mode: SessionMode,
    query: &str,
    cwd_hint: Option<&Path>,
) -> Result<PathBuf> {
    find_session_in(&flat_sessions_root_for(mode), query, cwd_hint)
}

pub fn find_session(query: &str, cwd_hint: Option<&Path>) -> Result<PathBuf> {
    find_session_for_mode(effective_session_mode_fast(None), query, cwd_hint)
}

/// Fork a FreeHand session into a new flat directory (`… (branch)`), optionally rewinding
/// to the first `rewind_users` user messages. Compatible with upstream FreeHand sessions.
pub fn fork_session_in(
    root: &Path,
    src_dir: &Path,
    explicit_id: Option<&str>,
    rewind_users: Option<usize>,
) -> Result<PathBuf> {
    fork_session_with_options_in(root, src_dir, explicit_id, rewind_users, None, None)
}

/// Fork a FreeHand session with optional `new_cwd` and `new_model` overrides persisted to
/// `session.json` and `config.json`, keeping `snapshots.json` synced when `rewind_users` truncates.
pub fn fork_session_with_options_in(
    root: &Path,
    src_dir: &Path,
    explicit_id: Option<&str>,
    rewind_users: Option<usize>,
    new_cwd: Option<&Path>,
    new_model: Option<&str>,
) -> Result<PathBuf> {
    let src_manifest = read_manifest(src_dir)?;
    let mut src_endpoint: FreehandEndpointConfig =
        serde_json::from_str(&fs::read_to_string(src_dir.join("config.json"))?)?;
    let effective_cwd = new_cwd
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(&src_manifest.cwd));
    if let Some(m) = new_model.filter(|s| !s.trim().is_empty()) {
        src_endpoint.model = m.to_string();
    }

    let new_dir = create_session_in(
        root,
        &effective_cwd,
        &src_endpoint,
        src_manifest.interactive,
        explicit_id,
    )?;

    let src_cwd_norm = dunce::canonicalize(Path::new(&src_manifest.cwd))
        .unwrap_or_else(|_| PathBuf::from(&src_manifest.cwd));
    let dst_cwd_norm =
        dunce::canonicalize(&effective_cwd).unwrap_or_else(|_| effective_cwd.clone());
    let same_cwd = src_cwd_norm == dst_cwd_norm;

    // Only copy snapshots.json when staying in the same working directory; snapshot commits
    // live in a per-workdir git store and would be invalid in a different directory.
    let src_snaps = src_dir.join("snapshots.json");
    if same_cwd && src_snaps.is_file() {
        fs::copy(&src_snaps, new_dir.join("snapshots.json"))?;
    }
    // Re-render prompt.md so `{transcript_path}` points to the NEW forked session!
    let new_prompt = render_prompt(&new_dir, src_manifest.interactive);
    atomic_write_bytes(&new_dir.join("prompt.md"), new_prompt.as_bytes())?;

    let src_journal = src_dir.join("log").join("journal.jsonl");
    if src_journal.is_file() {
        fs::copy(&src_journal, new_dir.join("log").join("journal.jsonl"))?;
    }

    let mut items = read_transcript_items(src_dir).unwrap_or_default();
    let mut messages = read_messages(src_dir);
    let mut meta = read_meta(src_dir);

    if !same_cwd {
        for m in &mut messages {
            m.commit = None;
        }
    }

    if let Some(keep_users) = rewind_users {
        let drop_commit = messages.get(keep_users).and_then(|m| m.commit.clone());
        items = truncate_items_to_user_count(&items, keep_users);
        messages.truncate(keep_users);
        // Keep snapshots.json in sync with truncated messages.json so future rewinds stay aligned.
        let snaps = crate::freehand::snapshots::WorkspaceSnapshots::new(&new_dir, &effective_cwd);
        let _ = snaps.truncate_from(drop_commit.as_deref(), keep_users);
        append_journal_event(
            &new_dir,
            &serde_json::json!({
                "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                "turn": meta.turn,
                "kind": "rewind",
                "users": keep_users,
            }),
        )?;
    }

    atomic_write_json(&new_dir.join("messages.json"), &messages)?;
    let raw = atomic_write_json(
        &new_dir.join("transcript.json"),
        &serde_json::json!({ "items": items }),
    )?;
    atomic_write_bytes(&new_dir.join(".state").join("transcript.last_good.json"), &raw)?;

    meta.status = "idle".to_string();
    meta.finish_summary = None;
    meta.transcript_sha = sha256_hex(&raw);
    meta.transcript_edit_pending = false;
    atomic_write_json(&new_dir.join(".state").join("meta.json"), &meta)?;

    let base_title = src_manifest
        .title
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let first = first_user_text(src_dir);
            if first.is_empty() { None } else { Some(first) }
        })
        .unwrap_or_else(|| "Untitled".to_string());
    let branch_title = if base_title.ends_with("(branch)") {
        base_title
    } else {
        format!("{base_title} (branch)")
    };
    let _ = set_title(&new_dir, &branch_title);

    Ok(new_dir)
}

/// Keep transcript items strictly before the `(keep_users + 1)`-th genuine user message.
pub fn truncate_items_to_user_count(items: &[Value], keep_users: usize) -> Vec<Value> {
    let mut seen = 0usize;
    let mut out = Vec::new();
    for item in items {
        if is_real_user_message(item) {
            if seen >= keep_users {
                break;
            }
            seen += 1;
        }
        out.push(item.clone());
    }
    out
}

pub fn is_real_user_message(item: &Value) -> bool {
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let text = extract_item_text(item);
    let trimmed = text.trim_start();
    !trimmed.starts_with("[harness]")
        && !trimmed.starts_with("<system-reminder>")
        && !crate::freehand::compaction::is_compaction_summary_text(trimmed)
}

/// Permanently delete a FreeHand session after acquiring non-blocking `.state/session.lock`
/// (refuses deletion while a turn is running in another process).
pub fn delete_session_in(sessions_root: &Path, query: &str) -> Result<String> {
    let dir = find_session_in(sessions_root, query, None)?;
    let guard = try_lock_session(&dir)?;
    let id = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(query)
        .to_string();
    // Move to a hidden tombstone while still holding `.state/session.lock`, then
    // release the lock fd BEFORE `remove_dir_all`. On NFS, unlinking an open
    // `.state/session.lock` triggers a `.nfs*` silly-rename that makes `rmdir`
    // fail with `ENOTEMPTY (Directory not empty)`.
    let tombstone = sessions_root.join(format!(
        ".deleting-{}-{}-{}",
        id,
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let target = if fs::rename(&dir, &tombstone).is_ok() {
        tombstone
    } else {
        dir
    };
    drop(guard);
    fs::remove_dir_all(&target)
        .with_context(|| format!("failed deleting session directory {}", target.display()))?;
    Ok(id)
}

pub fn delete_session_for_mode(mode: SessionMode, query: &str) -> Result<String> {
    delete_session_in(&flat_sessions_root_for(mode), query)
}

pub fn delete_session(query: &str) -> Result<String> {
    delete_session_for_mode(effective_session_mode_fast(None), query)
}

/// Read all valid JSON records from `log/journal.jsonl`.
pub fn read_journal_events(session_dir: &Path) -> Vec<Value> {
    let path = session_dir.join("log").join("journal.jsonl");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn is_synthetic_journal_user(ev: &Value) -> bool {
    if ev
        .get("context_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    ev.get("text")
        .and_then(Value::as_str)
        .map(str::trim_start)
        .is_some_and(|t| t.starts_with("<system-reminder>") || t.starts_with("[harness]"))
}

/// Apply `rewind` boundaries to journal events (matching upstream FreeHand `export.py::after_rewinds`, `#985`):
/// each `kind == "rewind"` drops everything from the `users`-th non-queued real user message onward,
/// while keeping everything the model later pruned via `transcript.json` self-edits or `/compact`.
pub fn filter_journal_after_rewinds(events: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(events.len());
    let mut user_starts: Vec<usize> = Vec::new();
    for ev in events {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "rewind" {
            // A `FilesOnly` rewind restores workspace files without rolling back conversation history.
            if ev.get("mode").and_then(Value::as_str) == Some("FilesOnly") {
                continue;
            }
            let keep = ev
                .get("users")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            if keep < user_starts.len() {
                out.truncate(user_starts[keep]);
                user_starts.truncate(keep);
            }
            continue;
        }
        if kind == "user"
            && !ev.get("queued").and_then(Value::as_bool).unwrap_or(false)
            && !is_synthetic_journal_user(&ev)
        {
            user_starts.push(out.len());
        }
        out.push(ev);
    }
    out
}

fn format_output_preview(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.trim_end_matches('\n').lines().collect();
    if lines.len() <= max_lines {
        return lines.join("\n");
    }
    let half = max_lines / 2;
    let omitted = lines.len() - max_lines;
    let mut out = Vec::with_capacity(max_lines + 1);
    out.extend_from_slice(&lines[..half]);
    let marker = format!("… {omitted} lines …");
    out.push(&marker);
    out.extend_from_slice(&lines[lines.len() - (max_lines - half)..]);
    out.join("\n")
}

/// Export a flat session (`prong` default or `--freehand`) as Markdown with explicit mode label.
/// Aligned with upstream FreeHand `session.py::export_markdown`: prefers the append-only
/// `log/journal.jsonl` (after rewind filtering) so turns the model later pruned or compacted out of
/// `transcript.json` are still preserved; falls back to `transcript.json` when no journal exists.
pub fn export_markdown_for_mode(session_dir: &Path, mode: SessionMode) -> Result<String> {
    let manifest = read_manifest(session_dir)?;
    let meta = read_meta_checked(session_dir);
    let title = manifest
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(&manifest.id);
    let model_part = fs::read_to_string(session_dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("model").and_then(Value::as_str).map(str::to_string));
    let mut md = format!(
        "# {title}\n\n- **Session ID**: `{}`\n- **Mode**: `{}`\n- **Directory**: `{}`\n",
        manifest.id,
        mode.as_str(),
        manifest.cwd,
    );
    if let Some(model) = model_part.filter(|m| !m.is_empty()) {
        md.push_str(&format!("- **Model**: `{model}`\n"));
    }
    md.push_str(&format!("- **Created**: {}\n\n---\n\n", manifest.created));

    let journal = filter_journal_after_rewinds(read_journal_events(session_dir));
    let has_journal_content = journal.iter().any(|ev| {
        matches!(
            ev.get("kind").and_then(Value::as_str),
            Some("user" | "assistant" | "tool_call" | "reasoning")
        )
    });

    if has_journal_content {
        for ev in &journal {
            let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
            match kind {
                "user" => {
                    let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                    let clean = text.rsplit("</context>").next().unwrap_or(text).trim();
                    if !clean.is_empty() {
                        if is_synthetic_journal_user(ev) {
                            md.push_str(&format!(
                                "<details>\n<summary>System Reminder</summary>\n\n```text\n{clean}\n```\n\n</details>\n\n"
                            ));
                        } else {
                            md.push_str(&format!("## User\n\n{clean}\n\n"));
                        }
                    }
                }
                "reasoning" => {
                    let text = ev.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !text.is_empty() {
                        md.push_str(&format!(
                            "<details>\n<summary>Reasoning</summary>\n\n{text}\n\n</details>\n\n"
                        ));
                    }
                }
                "assistant" => {
                    let text = ev.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !text.is_empty() {
                        md.push_str(&format!("## Assistant\n\n{text}\n\n"));
                    }
                }
                "tool_call" => {
                    let tool = ev
                        .get("tool")
                        .or_else(|| ev.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    if tool == "bash"
                        && let Some(cmd) = ev.get("command").and_then(Value::as_str)
                        && !cmd.is_empty()
                    {
                        md.push_str(&format!(
                            "### Tool Call (`bash`)\n\n```sh\n$ {cmd}\n```\n\n"
                        ));
                    } else {
                        let args = ev.get("args").and_then(Value::as_str).unwrap_or("{}");
                        md.push_str(&format!(
                            "### Tool Call (`{tool}`)\n\n```json\n{args}\n```\n\n"
                        ));
                    }
                }
                "tool_result" => {
                    let tool = ev
                        .get("tool")
                        .or_else(|| ev.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let raw_body = if let Some(out_path) = ev.get("output").and_then(Value::as_str)
                        && let Ok(file_text) = fs::read_to_string(out_path)
                    {
                        // Upstream `log/outputs/tNNN_cK.txt` begins with `$ <cmd>\n`; strip that header line.
                        if tool == "bash" && file_text.starts_with("$ ") {
                            file_text
                                .split_once('\n')
                                .map(|(_, rest)| rest.to_string())
                                .unwrap_or(file_text)
                        } else {
                            file_text
                        }
                    } else {
                        ev.get("result")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    };
                    let preview = format_output_preview(&raw_body, 60);
                    let exit_code = ev.get("exit_code").and_then(Value::as_i64);
                    let killed = ev.get("killed").and_then(Value::as_bool).unwrap_or(false);
                    let dur = ev.get("duration_s").and_then(Value::as_f64);
                    let status = if killed {
                        "killed (timeout)".to_string()
                    } else if let Some(code) = exit_code {
                        format!("exit {code}")
                    } else {
                        String::new()
                    };
                    let meta_tail = match (status.is_empty(), dur) {
                        (false, Some(d)) => format!(" [{status}, {d:.1}s]"),
                        (false, None) => format!(" [{status}]"),
                        (true, Some(d)) => format!(" [{d:.1}s]"),
                        (true, None) => String::new(),
                    };
                    if preview.is_empty() && !meta_tail.is_empty() {
                        md.push_str(&format!(
                            "### Tool Output (`{tool}`){meta_tail}\n\n"
                        ));
                    } else {
                        md.push_str(&format!(
                            "### Tool Output (`{tool}`){meta_tail}\n\n```text\n{preview}\n```\n\n"
                        ));
                    }
                }
                "transcript_edit" => {
                    let who = if ev.get("when").and_then(Value::as_str) == Some("between turns") {
                        "User edited"
                    } else {
                        "Model edited"
                    };
                    let before = ev.get("items_before").and_then(Value::as_u64).unwrap_or(0);
                    let after = ev.get("items_after").and_then(Value::as_u64).unwrap_or(0);
                    md.push_str(&format!(
                        "> `{who} transcript.json: {before} -> {after} items`\n\n"
                    ));
                }
                "compact" => {
                    let before = ev.get("items_before").and_then(Value::as_u64).unwrap_or(0);
                    let after = ev.get("items_after").and_then(Value::as_u64).unwrap_or(0);
                    md.push_str(&format!(
                        "> `Compacted transcript: {before} -> {after} items`\n\n"
                    ));
                }
                "transcript_revert" => {
                    md.push_str("> `API rejected edited transcript; restored transcript.last_good.json`\n\n");
                }
                _ => {}
            }
        }
    } else {
        let items = read_transcript_items(session_dir)?;
        for item in &items {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "user" {
                let text = extract_item_text(item);
                if text.starts_with("[harness]") {
                    md.push_str(&format!("> `{}`\n\n", text.trim()));
                } else {
                    let clean = text.rsplit("</context>").next().unwrap_or(&text).trim();
                    md.push_str(&format!("## User\n\n{clean}\n\n"));
                }
            } else if role == "assistant" {
                let text = extract_item_text(item);
                if !text.trim().is_empty() {
                    md.push_str(&format!("## Assistant\n\n{}\n\n", text.trim()));
                }
            } else if item_type == "function_call" {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("bash");
                let args = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                md.push_str(&format!(
                    "### Tool Call (`{name}`)\n\n```json\n{args}\n```\n\n"
                ));
            } else if item_type == "function_call_output" {
                let output = item.get("output").and_then(Value::as_str).unwrap_or("");
                let preview = format_output_preview(output, 60);
                md.push_str(&format!("### Tool Output\n\n```text\n{preview}\n```\n\n"));
            }
        }
    }

    if let Some(m) = meta
        && (m.model_calls > 0 || m.tool_calls > 0 || m.input_tokens > 0)
    {
        let cached_pct = if m.input_tokens > 0 {
            (100.0 * m.cached_tokens as f64 / m.input_tokens as f64).round() as u64
        } else {
            0
        };
        md.push_str(&format!(
            "---\n\n{} model calls · {} tool calls · input {} tokens ({}% cached) · output {} · reasoning {}\n",
            m.model_calls,
            m.tool_calls,
            m.input_tokens,
            cached_pct,
            m.output_tokens,
            m.reasoning_tokens
        ));
    }

    Ok(md)
}

/// Export a flat session transcript as Markdown using the active CLI session mode.
pub fn export_markdown(session_dir: &Path) -> Result<String> {
    export_markdown_for_mode(session_dir, effective_session_mode_fast(None))
}
