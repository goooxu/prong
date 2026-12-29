//! Authentic FreeHand Bitter-Lesson runtime in pure Rust:
//! - Minimal ~200-word prompt (`prompt.md`) + single `bash` tool
//! - Model-editable `transcript.json` with SHA-256 change detection (between turns & mid-turn)
//! - Automatic rollback to `.state/transcript.last_good.json` on invalid JSON or API HTTP 400 rejection
//! - Per-turn context/token/elapsed meter (`[harness] turn N | context ...`)
//! - FreeHand-aligned compaction: manual `/compact` + edge-of-window & overflow fallback
//! - External `git` workspace snapshots before each user turn (`/rewind`)
//! - OpenAI Responses API client with SSE streaming + automatic non-streaming fallback + keyless custom endpoints

use crate::freehand::compaction::{
    DEFAULT_KEEP_RECENT_TOKENS, assemble_compacted_items, build_compaction_prompt,
    chunk_items_for_budget, compaction_input_budget_tokens, compaction_system_prompt,
    edge_compaction_threshold, estimate_items_tokens, estimate_str_tokens,
    is_context_overflow_error, prepare_compaction,
};
use crate::freehand::prong_tools::{ChildMessageInbox, ProngToolkit};
use crate::freehand::snapshots::{RewindSummary, WorkspaceSnapshots};
use crate::freehand::store::{
    SessionMeta, append_journal_event, append_user_message_record, atomic_write_bytes,
    atomic_write_json, extract_item_text, parse_transcript_items, read_manifest, read_messages,
    read_meta_checked, read_transcript_items, sha256_hex, truncate_items_to_user_count,
    try_lock_session,
};
use crate::freehand::{FreehandEndpointConfig, SessionMode, flat_snapshots_root_for};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command as TokioCommand;
use tokio_util::sync::CancellationToken;

const MAX_INLINE_TOOL_OUTPUT_BYTES: usize = 32 * 1024;

/// Live events emitted to interactive or headless callers during a FreeHand turn.
#[derive(Debug, Clone)]
pub enum FreehandEvent {
    TextDelta(String),
    ReasoningDelta {
        delta: String,
        stream_start_ms: i64,
    },
    TextComplete(String),
    ToolCall {
        call_id: String,
        command: String,
    },
    ToolResult {
        call_id: String,
        exit_code: i32,
        output_preview: String,
    },
    HarnessNote(String),
    Meter(String),
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub session_id: String,
    pub reply: String,
    pub turns_total: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub last_context_tokens: u64,
    pub transcript_edits: u64,
    pub hit_max_rounds: bool,
}

#[derive(Debug)]
struct ApiResponse {
    output_items: Vec<Value>,
    assistant_text: String,
    reasoning_text: String,
    input_tokens: u64,
    cached_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
    incomplete_details: Option<Value>,
}

struct BashExecResult {
    exit_code: i32,
    killed: bool,
    duration_s: f64,
    chars: usize,
    output_path: Option<PathBuf>,
    rendered: String,
}

#[derive(Debug)]
enum ApiCallError {
    Http {
        status: u16,
        body: String,
        retry_after_secs: Option<u64>,
        should_retry: Option<bool>,
    },
    Stream {
        message: String,
        partial_output: bool,
    },
    Transport {
        err: anyhow::Error,
        retryable: bool,
        cancelled: bool,
        partial_output: bool,
    },
}

fn extract_retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|s| s.min(xai_grok_sampler::MAX_RETRY_AFTER_SECS))
}

fn extract_should_retry_header(headers: &reqwest::header::HeaderMap) -> Option<bool> {
    headers
        .get("x-should-retry")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("true") {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            }
        })
}

fn is_per_minute_request_too_large(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("request too large") && lower.contains("tokens per min")
}

impl ApiCallError {
    fn cancelled() -> Self {
        Self::Transport {
            err: anyhow::anyhow!("cancelled by user"),
            retryable: false,
            cancelled: true,
            partial_output: false,
        }
    }

    fn non_retryable_transport(err: anyhow::Error) -> Self {
        Self::Transport {
            err,
            retryable: false,
            cancelled: false,
            partial_output: false,
        }
    }

    fn retryable_transport(err: anyhow::Error, partial_output: bool) -> Self {
        Self::Transport {
            err,
            retryable: true,
            cancelled: false,
            partial_output,
        }
    }

    fn is_bad_request(&self) -> bool {
        matches!(self, Self::Http { status: 400 | 422, .. })
    }

    fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Http { status: 401, .. })
    }

    fn is_context_overflow(&self) -> bool {
        match self {
            Self::Http { status, body, .. } => is_context_overflow_error(Some(*status), body),
            Self::Stream { message, .. } => is_context_overflow_error(None, message),
            Self::Transport { .. } => false,
        }
    }

    fn is_streaming_disabled(&self) -> bool {
        matches!(
            self,
            Self::Http { status: 400, body, .. }
                if body.to_ascii_lowercase().contains("streaming is disabled")
                    || body.to_ascii_lowercase().contains("stream is not supported")
        )
    }

    /// Classify retry eligibility using the same rules as `--grok` (`xai-grok-sampler::retry`).
    /// Returns `Some((is_rate_limited, is_transport_error, retry_after_secs, summary))` when retryable.
    fn retry_class(&self) -> Option<(bool, bool, Option<u64>, String)> {
        if self.is_context_overflow() {
            return None;
        }
        match self {
            Self::Http {
                status,
                body,
                retry_after_secs,
                should_retry,
            } => {
                if *should_retry == Some(false)
                    || xai_grok_sampling_types::is_context_length_error(body)
                {
                    return None;
                }
                if *status == 429 {
                    if retry_after_secs.is_none() && is_per_minute_request_too_large(body) {
                        return None;
                    }
                    return Some((true, false, *retry_after_secs, "HTTP 429 rate limited".into()));
                }
                let ok_status = reqwest::StatusCode::from_u16(*status)
                    .is_ok_and(xai_grok_sampling_types::is_retryable_api_status);
                if ok_status {
                    return Some((false, false, *retry_after_secs, format!("HTTP {status}")));
                }
                None
            }
            Self::Stream {
                message,
                partial_output,
            } => {
                if xai_grok_sampling_types::is_context_length_error(message) {
                    return None;
                }
                let summary = if *partial_output {
                    "stream interrupted mid-response; discarding partial output"
                } else {
                    "stream interrupted"
                };
                Some((false, false, None, summary.into()))
            }
            Self::Transport {
                retryable: true,
                cancelled: false,
                partial_output,
                ..
            } => {
                let summary = if *partial_output {
                    "connection dropped mid-response; discarding partial output"
                } else {
                    "connection error"
                };
                Some((false, true, None, summary.into()))
            }
            Self::Transport { .. } => None,
        }
    }

    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Http { status, body, .. } => {
                anyhow::anyhow!("Responses API error (HTTP {status}): {body}")
            }
            Self::Stream { message, .. } => {
                anyhow::anyhow!("Responses API stream error: {message}")
            }
            Self::Transport { err, .. } => err,
        }
    }
}

pub struct FreehandAgent {
    pub session_dir: PathBuf,
    pub session_id: String,
    pub cwd: PathBuf,
    pub mode: SessionMode,
    pub endpoint: FreehandEndpointConfig,
    pub prompt: String,
    pub items: Vec<Value>,
    pub meta: SessionMeta,
    transcript_sha: String,
    saved_len: usize,
    saved_bytes: usize,
    edited_pending: bool,
    pending_notes: Vec<String>,
    streaming_disabled: bool,
    http: reqwest::Client,
    started_at: Instant,
    snapshots: WorkspaceSnapshots,
    toolkit: Option<ProngToolkit>,
    child_inbox: Option<ChildMessageInbox>,
}

impl FreehandAgent {
    /// Open an existing FreeHand session directory and load its persisted transcript & state.
    pub fn open(session_dir: PathBuf, endpoint: FreehandEndpointConfig) -> Result<Self> {
        Self::open_with_mode(session_dir, endpoint, SessionMode::Freehand)
    }

    /// Open an existing flat session directory (`Prong` default or `Freehand`) and load its state.
    pub fn open_with_mode(
        session_dir: PathBuf,
        endpoint: FreehandEndpointConfig,
        mode: SessionMode,
    ) -> Result<Self> {
        let manifest = read_manifest(&session_dir)?;
        let cwd = PathBuf::from(&manifest.cwd);
        let prompt = fs::read_to_string(session_dir.join("prompt.md")).unwrap_or_else(|_| {
            crate::freehand::store::render_prompt_for_mode(
                mode,
                &session_dir,
                &cwd,
                manifest.interactive,
            )
        });
        let (mut meta, meta_recovered) = match read_meta_checked(&session_dir) {
            Some(m) => (m, false),
            None => (SessionMeta::default(), true),
        };
        if meta_recovered {
            meta.turn = recover_last_turn(&session_dir);
        }
        if meta.t0 <= 0.0 {
            meta.t0 = Utc::now().timestamp_millis() as f64 / 1000.0;
        }
        let edited_pending = meta.transcript_edit_pending;

        let transcript_path = session_dir.join("transcript.json");
        let (items, transcript_sha, saved_bytes) = if transcript_path.is_file() {
            let raw = fs::read(&transcript_path)?;
            let raw_str = String::from_utf8_lossy(&raw);
            match parse_transcript_items(&raw_str) {
                Ok(parsed) => (parsed, sha256_hex(&raw), raw.len()),
                Err(_) => {
                    let last_good = session_dir
                        .join(".state")
                        .join("transcript.last_good.json");
                    if last_good.is_file() {
                        let fallback_raw = fs::read_to_string(&last_good)?;
                        let parsed = parse_transcript_items(&fallback_raw).unwrap_or_default();
                        (parsed, String::new(), 0)
                    } else {
                        (Vec::new(), String::new(), 0)
                    }
                }
            }
        } else {
            (Vec::new(), String::new(), 0)
        };
        let saved_len = items.len();

        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(90))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .tcp_nodelay(true)
            .http2_keep_alive_interval(Duration::from_secs(15))
            .http2_keep_alive_timeout(Duration::from_secs(5))
            .http2_keep_alive_while_idle(true)
            .build()
            .context("failed constructing HTTP client")?;

        let snapshots = WorkspaceSnapshots::with_store_root(
            &session_dir,
            &cwd,
            &flat_snapshots_root_for(mode),
        );

        Ok(Self {
            session_id: manifest.id,
            cwd,
            mode,
            endpoint,
            prompt,
            items,
            meta,
            transcript_sha,
            saved_len,
            saved_bytes,
            edited_pending,
            pending_notes: Vec::new(),
            streaming_disabled: false,
            http,
            started_at: Instant::now(),
            snapshots,
            session_dir,
            toolkit: None,
            child_inbox: None,
        })
    }

    /// Attach Prong's 17-tool + Grok security review toolkit (used by `SessionMode::Prong`).
    pub(crate) fn attach_prong_toolkit(&mut self, toolkit: ProngToolkit) {
        self.toolkit = Some(toolkit);
    }

    /// Attach a coordinator-managed active-message inbox for child subagents so
    /// `send_subagent_message` deliveries are consumed live between tool rounds.
    pub(crate) fn attach_child_inbox(&mut self, inbox: ChildMessageInbox) {
        self.child_inbox = Some(inbox);
    }

    #[doc(hidden)]
    pub async fn attach_default_prong_toolkit_for_test(&mut self, yolo_mode: bool) -> Result<()> {
        let tk = ProngToolkit::new(crate::freehand::prong_tools::ProngToolkitOptions {
            session_id: agent_client_protocol::SessionId::new(self.session_id.clone()),
            cwd: self.cwd.clone(),
            session_dir: self.session_dir.clone(),
            endpoint: self.endpoint.clone(),
            gateway: None,
            interactive: false,
            yolo_mode,
            permission_mode_hint: None,
            cli_permission_rules: vec![],
            inherited_permissions: None,
            subagent_depth: 0,
            wake_tx: None,
        })
        .await?;
        self.toolkit = Some(tk);
        Ok(())
    }

    #[doc(hidden)]
    pub async fn attach_auto_mode_prong_toolkit_for_test(
        &mut self,
        gateway: xai_acp_lib::AcpAgentGatewaySender,
    ) -> Result<()> {
        let tk = ProngToolkit::new(crate::freehand::prong_tools::ProngToolkitOptions {
            session_id: agent_client_protocol::SessionId::new(self.session_id.clone()),
            cwd: self.cwd.clone(),
            session_dir: self.session_dir.clone(),
            endpoint: self.endpoint.clone(),
            gateway: Some(gateway),
            interactive: false,
            yolo_mode: false,
            permission_mode_hint: None,
            cli_permission_rules: vec![],
            inherited_permissions: None,
            subagent_depth: 0,
            wake_tx: None,
        })
        .await?;
        self.toolkit = Some(tk);
        Ok(())
    }

    #[doc(hidden)]
    pub async fn exec_prong_tool_for_test(
        &self,
        call_id: &str,
        name: &str,
        args_raw: &str,
        cancel: &CancellationToken,
    ) -> String {
        self.toolkit
            .as_ref()
            .expect("toolkit must be attached")
            .execute_tool_call(call_id, name, args_raw, cancel)
            .await
            .output_text
    }

    /// System instructions sent to the model: base `prompt.md` plus any discovered `AGENTS.md` /
    /// `.prong/rules/*.md` project instructions when running in default `prong` mode.
    fn effective_instructions(&self) -> String {
        match self.toolkit.as_ref().and_then(|tk| tk.project_instructions()) {
            Some(extra) if !extra.trim().is_empty() => {
                format!("{}\n\n{}", self.prompt.trim_end(), extra.trim_start())
            }
            _ => self.prompt.clone(),
        }
    }

    /// Disable per-turn git workspace snapshots (used by child subagents).
    pub(crate) fn disable_snapshots(&mut self, reason: impl Into<String>) {
        self.snapshots = WorkspaceSnapshots::disabled(&self.session_dir, &self.cwd, reason);
    }

    /// Sync updated model / effort config to the attached [`ProngToolkit`] (Auto-review classifier & subagents).
    pub(crate) async fn sync_toolkit_endpoint(&self) {
        if let Some(ref tk) = self.toolkit {
            tk.sync_endpoint(self.endpoint.clone()).await;
        }
    }

    /// Returns `true` if `task_id` was already reported/consumed in the attached [`ProngToolkit`].
    pub(crate) async fn is_task_completion_reported(&self, task_id: &str) -> bool {
        match self.toolkit.as_ref() {
            Some(tk) => tk.is_task_completion_reported(task_id).await,
            None => false,
        }
    }

    /// Marks `task_id` reported in the attached [`ProngToolkit`] so duplicate wakes/reminders cannot fire.
    pub(crate) async fn mark_task_completion_reported(&self, task_id: &str) {
        if let Some(ref tk) = self.toolkit {
            tk.mark_task_completion_reported(task_id).await;
        }
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.session_dir.join("transcript.json")
    }

    pub fn last_good_path(&self) -> PathBuf {
        self.session_dir
            .join(".state")
            .join("transcript.last_good.json")
    }

    pub fn snapshots_disabled_reason(&self) -> Option<&str> {
        self.snapshots.disabled_reason()
    }

    /// Atomically write `transcript.json`. Promotes to `.state/transcript.last_good.json`
    /// ONLY when `good && !self.edited_pending`.
    pub fn save_transcript(&mut self, good: bool) -> Result<()> {
        self.meta.transcript_edit_pending = self.edited_pending;
        let payload = json!({ "items": self.items });
        let raw = atomic_write_json(&self.transcript_path(), &payload)?;
        self.saved_bytes = raw.len();
        self.transcript_sha = sha256_hex(&raw);
        self.saved_len = self.items.len();
        self.meta.transcript_sha = self.transcript_sha.clone();
        if good && !self.edited_pending {
            atomic_write_bytes(&self.last_good_path(), &raw)?;
        }
        Ok(())
    }

    /// Total elapsed seconds since session start (`meta.t0`), preserved across resumes.
    fn elapsed_secs(&self) -> f64 {
        let now = Utc::now().timestamp_millis() as f64 / 1000.0;
        if self.meta.t0 > 0.0 {
            (now - self.meta.t0).max(0.0)
        } else {
            self.started_at.elapsed().as_secs_f64()
        }
    }

    pub fn save_meta(&mut self) -> Result<()> {
        self.meta.elapsed_s = (self.elapsed_secs() * 10.0).round() / 10.0;
        atomic_write_json(&self.session_dir.join(".state").join("meta.json"), &self.meta)?;
        Ok(())
    }

    /// Detect whether the model or user modified `transcript.json` since our last save.
    /// Preserves any in-flight tail items appended after `saved_len` (mid-turn bash edits).
    pub fn load_transcript_if_edited(
        &mut self,
        when: &str,
        on_event: &mut impl FnMut(FreehandEvent),
    ) {
        let path = self.transcript_path();
        let Ok(raw) = fs::read(&path) else {
            return;
        };
        let disk_sha = sha256_hex(&raw);
        if disk_sha == self.transcript_sha {
            return;
        }

        let tail = self
            .items
            .get(self.saved_len..)
            .unwrap_or_default()
            .to_vec();
        let raw_str = String::from_utf8_lossy(&raw);
        let parsed = match parse_transcript_items(&raw_str) {
            Ok(v) => v,
            Err(err) => {
                let note = format!(
                    "[harness] transcript.json was edited but could not be loaded ({err}); the previous transcript is used."
                );
                self.pending_notes.push(note.clone());
                on_event(FreehandEvent::HarnessNote(note));
                self.transcript_sha = disk_sha;
                return;
            }
        };

        let before = self.saved_len;
        let after = parsed.len();
        let tail_len = tail.len();

        let mut merged = parsed;
        merged.extend(tail);
        self.items = merged;
        self.transcript_sha = disk_sha;
        self.edited_pending = true;
        self.meta.transcript_edits += 1;

        let kept_suffix = if tail_len > 0 {
            format!("; the {tail_len} item(s) of the current turn were appended after them")
        } else {
            String::new()
        };
        let note = format!(
            "[harness] loaded your edited transcript.json ({before} -> {after} items{kept_suffix})."
        );
        self.pending_notes.push(note.clone());
        on_event(FreehandEvent::HarnessNote(note));

        let _ = append_journal_event(
            &self.session_dir,
            &json!({
                "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                "turn": self.meta.turn,
                "kind": "transcript_edit",
                "when": when,
                "items_before": before,
                "items_after": after,
                "tail": tail_len,
                "bytes_before": self.saved_bytes,
                "bytes_after": raw.len(),
            }),
        );
    }

    fn flush_pending_notes(&mut self) {
        if self.pending_notes.is_empty() {
            return;
        }
        let combined = self.pending_notes.join("\n");
        self.pending_notes.clear();
        self.items.push(user_text_item(&combined));
    }

    fn format_meter(&self) -> String {
        let used = if self.meta.last_context_tokens > 0 {
            self.meta.last_context_tokens
        } else {
            estimate_items_tokens(&self.items) as u64
        };
        let window_part = match self.endpoint.context_window {
            Some(w) if w > 0 => {
                let pct = (used as f64 / w as f64 * 100.0).min(999.9);
                format!("/{} ({pct:.0}%)", format_compact_tokens(w))
            }
            _ => String::new(),
        };
        let base = format!(
            "[harness] turn {} | context {}{} | total in {} out {}",
            self.meta.turn,
            format_compact_tokens(used),
            window_part,
            format_compact_tokens(self.meta.input_tokens),
            format_compact_tokens(self.meta.output_tokens),
        );
        if self.mode == SessionMode::Prong {
            base
        } else {
            format!("{base} | elapsed {}", format_compact_elapsed(self.elapsed_secs()))
        }
    }

    /// Execute one full interactive/headless user turn (model <-> tool loop until
    /// the model replies without a tool call or hits `max_rounds`).
    pub async fn run_user_turn(
        &mut self,
        user_input: &str,
        max_rounds: Option<usize>,
        cancel: CancellationToken,
        on_event: impl FnMut(FreehandEvent),
    ) -> Result<TurnOutcome> {
        self.run_turn_inner(user_input, true, max_rounds, cancel, on_event)
            .await
    }

    /// Execute a server-initiated synthetic wake turn (e.g., completed background bash task or
    /// background subagent): skips user-turn snapshots and `messages.json`, appends the
    /// `<system-reminder>` notification into `transcript.json`, and runs the full model+tool loop.
    pub async fn run_synthetic_turn(
        &mut self,
        wake_message: &str,
        max_rounds: Option<usize>,
        cancel: CancellationToken,
        on_event: impl FnMut(FreehandEvent),
    ) -> Result<TurnOutcome> {
        self.run_turn_inner(wake_message, false, max_rounds, cancel, on_event)
            .await
    }

    async fn run_turn_inner(
        &mut self,
        user_input: &str,
        record_user_turn: bool,
        max_rounds: Option<usize>,
        cancel: CancellationToken,
        mut on_event: impl FnMut(FreehandEvent),
    ) -> Result<TurnOutcome> {
        let _lock = try_lock_session(&self.session_dir)?;

        // Reload any external edits to transcript.json made between turns
        self.load_transcript_if_edited("between turns", &mut on_event);

        // Record pre-turn git workspace snapshot & upstream-compatible messages.json record
        let start_commit = if record_user_turn {
            let items_before = self.items.len();
            let commit = match self.snapshots.checkpoint(user_input) {
                Ok(Some(entry)) => Some(entry.commit),
                Ok(None) => None,
                Err(err) => {
                    let note = format!("[harness] snapshot checkpoint skipped ({err})");
                    on_event(FreehandEvent::HarnessNote(note));
                    None
                }
            };
            let _user_index = append_user_message_record(
                &self.session_dir,
                user_input,
                items_before,
                commit.clone(),
            )?;
            commit
        } else {
            None
        };

        self.flush_pending_notes();
        self.items.push(user_text_item(user_input));
        let mut user_ev = json!({
            "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
            "turn": self.meta.turn,
            "kind": "user",
            "text": user_input,
        });
        if !record_user_turn
            && let Some(obj) = user_ev.as_object_mut()
        {
            obj.insert("context_only".into(), json!(true));
        }
        let _ = append_journal_event(&self.session_dir, &user_ev);

        self.meta.status = "running".to_string();
        self.save_transcript(false)?;
        self.save_meta()?;

        let loop_res: Result<(String, bool)> = async {
            let mut final_reply = String::new();
            let mut hit_max_rounds = false;
            let mut round: usize = 0;

            loop {
            if let Some(limit) = max_rounds
                && round >= limit
            {
                hit_max_rounds = true;
                let note = format!(
                    "[harness] reached max tool rounds ({limit}); send another message to continue."
                );
                on_event(FreehandEvent::HarnessNote(note));
                break;
            }
            if cancel.is_cancelled() {
                self.pending_notes
                    .push("[harness] the user interrupted your previous turn.".to_string());
                break;
            }

            // Pick up any transcript.json edit right before sending the API call
            if round > 0 {
                self.load_transcript_if_edited("before the call", &mut on_event);
            }
            self.flush_pending_notes();

            // FreeHand edge-of-window fallback compaction: when context exceeds
            // `context_window - 16,384`, compact before the call would inevitably overflow.
            let mut compacted_this_round = false;
            if let Some(limit) = edge_compaction_threshold(self.endpoint.context_window) {
                let current_ctx = self.estimate_current_context_tokens();
                if current_ctx > limit {
                    match self
                        .compact_context_inner(None, "fallback", &cancel, &mut on_event)
                        .await
                    {
                        Ok(Some(_)) => {
                            compacted_this_round = true;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let _ = append_journal_event(
                                &self.session_dir,
                                &json!({
                                    "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                                    "turn": self.meta.turn,
                                    "kind": "compaction_failed",
                                    "reason": "fallback",
                                    "error": err.to_string(),
                                }),
                            );
                        }
                    }
                }
            }

            let current_prompt = (round == 0).then_some(user_input);
            let call_started = Instant::now();
            let resp = self
                .call_model_with_rollback(
                    current_prompt,
                    compacted_this_round,
                    &cancel,
                    &mut on_event,
                )
                .await?;
            let call_duration_s = (call_started.elapsed().as_secs_f64() * 10.0).round() / 10.0;

            // API accepted our transcript -> clear pending edit flag!
            self.edited_pending = false;
            self.meta.turn += 1;
            self.meta.model_calls += 1;
            self.meta.input_tokens += resp.input_tokens;
            self.meta.cached_tokens += resp.cached_tokens;
            self.meta.output_tokens += resp.output_tokens;
            self.meta.reasoning_tokens += resp.reasoning_tokens;
            self.meta.total_tokens += resp.total_tokens;
            if resp.input_tokens > 0 {
                self.meta.last_context_tokens = resp.input_tokens + resp.output_tokens;
            } else {
                self.meta.last_context_tokens = estimate_items_tokens(&self.items) as u64;
            }

            let _ = append_journal_event(
                &self.session_dir,
                &json!({
                    "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                    "turn": self.meta.turn,
                    "kind": "model_call",
                    "model": self.endpoint.model,
                    "input_tokens": resp.input_tokens,
                    "cached_tokens": resp.cached_tokens,
                    "output_tokens": resp.output_tokens,
                    "reasoning_tokens": resp.reasoning_tokens,
                    "duration_s": call_duration_s,
                }),
            );

            if !resp.reasoning_text.trim().is_empty() {
                let _ = append_journal_event(
                    &self.session_dir,
                    &json!({
                        "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                        "turn": self.meta.turn,
                        "kind": "reasoning",
                        "text": resp.reasoning_text,
                    }),
                );
            }

            // Append native output items from the model
            for out_item in &resp.output_items {
                self.items.push(out_item.clone());
            }

            if !resp.assistant_text.is_empty() {
                final_reply = resp.assistant_text.clone();
                on_event(FreehandEvent::TextComplete(resp.assistant_text.clone()));
                let _ = append_journal_event(
                    &self.session_dir,
                    &json!({
                        "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                        "turn": self.meta.turn,
                        "kind": "assistant",
                        "text": resp.assistant_text,
                    }),
                );
            }

            if let Some(inc) = resp.incomplete_details {
                let note = format!("[harness] the model response was cut off: {inc}");
                self.pending_notes.push(note.clone());
                on_event(FreehandEvent::HarnessNote(note));
            }

            // Extract function_call items
            let tool_calls: Vec<(String, String, String)> = resp
                .output_items
                .iter()
                .filter(|it| it.get("type").and_then(Value::as_str) == Some("function_call"))
                .map(|it| {
                    let call_id = it
                        .get("call_id")
                        .or_else(|| it.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("call_0")
                        .to_string();
                    let name = it
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("bash")
                        .to_string();
                    let arguments = it
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}")
                        .to_string();
                    (call_id, name, arguments)
                })
                .collect();

            // Persist transcript BEFORE executing bash so the model sees up-to-date transcript.json
            // AND `saved_len` marks where mid-turn tool results will attach if the model edits it!
            let meter = self.format_meter();
            if tool_calls.is_empty() {
                // If this agent is a child subagent and parent messages arrived while the model
                // was producing its reply, consume them and run another round before finishing —
                // unless we have already reached `max_rounds`, in which case close cleanly.
                if let Some(ref inbox) = self.child_inbox {
                    let can_continue =
                        !cancel.is_cancelled() && max_rounds.is_none_or(|limit| round + 1 < limit);
                    if can_continue && let Some(queued) = inbox.close_if_empty() {
                        self.items.push(user_text_item(&meter));
                        on_event(FreehandEvent::Meter(meter));
                        for msg in queued {
                            let _ = append_journal_event(
                                &self.session_dir,
                                &json!({
                                    "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                                    "turn": self.meta.turn,
                                    "kind": "user",
                                    "text": msg,
                                    "context_only": true,
                                }),
                            );
                            self.items.push(user_text_item(&msg));
                        }
                        self.save_transcript(false)?;
                        self.save_meta()?;
                        round += 1;
                        continue;
                    }
                    inbox.close();
                }
                self.items.push(user_text_item(&meter));
                on_event(FreehandEvent::Meter(meter));
                self.save_transcript(true)?;
                self.save_meta()?;
                break;
            }

            // Save clean transcript snapshot before tool calls execute
            self.save_transcript(true)?;

            if let Some(ref tk) = self.toolkit {
                tk.update_classifier_transcript(&self.items);
            }

            for (call_idx, (call_id, name, args_raw)) in tool_calls.into_iter().enumerate() {
                let call_num = call_idx + 1;
                if cancel.is_cancelled() {
                    self.items.push(json!({
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": "[harness] cancelled by user"
                    }));
                    continue;
                }
                let output = if self.toolkit.is_some() {
                    self.meta.tool_calls += 1;
                    if name == "run_terminal_cmd" || name == "bash" {
                        self.meta.bash_calls += 1;
                    }
                    let _ = append_journal_event(
                        &self.session_dir,
                        &json!({
                            "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                            "turn": self.meta.turn,
                            "kind": "tool_call",
                            "call_id": call_id,
                            "tool": name,
                            "name": name,
                            "args": args_raw,
                        }),
                    );
                    let tool_started = Instant::now();
                    let outcome = self
                        .toolkit
                        .as_ref()
                        .expect("checked is_some")
                        .execute_tool_call(&call_id, &name, &args_raw, &cancel)
                        .await;
                    let duration_s =
                        (tool_started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                    let terminal_log = self
                        .session_dir
                        .join("terminal")
                        .join(format!("{call_id}.log"));
                    let mut result_event = json!({
                        "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                        "turn": self.meta.turn,
                        "kind": "tool_result",
                        "call_id": call_id,
                        "tool": name,
                        "name": name,
                        "exit_code": outcome.exit_code,
                        "denied": outcome.denied,
                        "duration_s": duration_s,
                        "chars": outcome.output_text.len(),
                    });
                    if let Some(obj) = result_event.as_object_mut() {
                        if terminal_log.is_file() {
                            obj.insert(
                                "output".into(),
                                json!(terminal_log.to_string_lossy().to_string()),
                            );
                        } else {
                            obj.insert("result".into(), json!(outcome.output_text));
                        }
                        if let Some(ev) = outcome.permission_event.as_ref() {
                            obj.insert("user_prompted".into(), json!(ev.user_prompted));
                            if let Some(reason) = ev.decision_reason.as_deref() {
                                obj.insert("permission_reason".into(), json!(reason));
                            }
                            if let Some(src) = ev.classifier_source.as_deref() {
                                obj.insert("classifier_source".into(), json!(src));
                            }
                            if let Some(ms) = ev.classifier_latency_ms {
                                obj.insert("classifier_latency_ms".into(), json!(ms));
                            }
                            if let Some(cr) = ev.classifier_reason.as_deref() {
                                obj.insert("classifier_reason".into(), json!(cr));
                            }
                            if let Some(ms) = ev.wait_ms {
                                obj.insert("permission_wait_ms".into(), json!(ms));
                            }
                        }
                    }
                    let _ = append_journal_event(&self.session_dir, &result_event);
                    outcome.output_text
                } else if name == "bash" {
                    self.meta.tool_calls += 1;
                    self.meta.bash_calls += 1;
                    let parsed_args: Value =
                        serde_json::from_str(&args_raw).unwrap_or_else(|_| json!({}));
                    let cmd = parsed_args
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let timeout_s = parsed_args
                        .get("timeout_s")
                        .and_then(Value::as_u64)
                        .unwrap_or(self.endpoint.bash_timeout_s)
                        .clamp(1, 3600);

                    on_event(FreehandEvent::ToolCall {
                        call_id: call_id.clone(),
                        command: cmd.clone(),
                    });
                    let _ = append_journal_event(
                        &self.session_dir,
                        &json!({
                            "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                            "turn": self.meta.turn,
                            "kind": "tool_call",
                            "call_id": call_id,
                            "tool": "bash",
                            "name": "bash",
                            "command": cmd,
                            "args": args_raw,
                        }),
                    );

                    let bash_res = self
                        .execute_bash(&cmd, timeout_s, call_num, &cancel)
                        .await;

                    let preview: String =
                        bash_res.rendered.lines().take(8).collect::<Vec<_>>().join("\n");
                    on_event(FreehandEvent::ToolResult {
                        call_id: call_id.clone(),
                        exit_code: bash_res.exit_code,
                        output_preview: preview,
                    });
                    let mut result_event = json!({
                        "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                        "turn": self.meta.turn,
                        "kind": "tool_result",
                        "call_id": call_id,
                        "tool": "bash",
                        "exit_code": bash_res.exit_code,
                        "killed": bash_res.killed,
                        "duration_s": bash_res.duration_s,
                        "chars": bash_res.chars,
                    });
                    if let Some(obj) = result_event.as_object_mut() {
                        if let Some(path) = bash_res.output_path.as_ref() {
                            obj.insert(
                                "output".into(),
                                json!(path.to_string_lossy().to_string()),
                            );
                        } else {
                            obj.insert("result".into(), json!(bash_res.rendered));
                        }
                    }
                    let _ = append_journal_event(&self.session_dir, &result_event);
                    bash_res.rendered
                } else {
                    format!("Unknown tool '{name}'. Only `bash` is available in FreeHand mode.")
                };

                self.items.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }

            // Detect mid-turn edits to transcript.json made by the bash tool!
            self.load_transcript_if_edited("mid-turn after bash", &mut on_event);
            self.pending_notes.push(meter.clone());
            on_event(FreehandEvent::Meter(meter));
            self.flush_pending_notes();
            if let Some(ref inbox) = self.child_inbox {
                for msg in inbox.drain() {
                    let _ = append_journal_event(
                        &self.session_dir,
                        &json!({
                            "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                            "turn": self.meta.turn,
                            "kind": "user",
                            "text": msg,
                            "context_only": true,
                        }),
                    );
                    self.items.push(user_text_item(&msg));
                }
            }
            self.save_transcript(false)?;
            self.save_meta()?;
            round += 1;
            }
            Ok((final_reply, hit_max_rounds))
        }
        .await;

        if let Some(ref commit) = start_commit {
            let _ = self.snapshots.finish(commit);
        }
        self.meta.status = "idle".to_string();
        // Only promote to `.state/transcript.last_good.json` when the turn succeeded;
        // a failed turn must never overwrite the last API-accepted rollback baseline.
        let _ = self.save_transcript(loop_res.is_ok() && !self.edited_pending);
        let _ = self.save_meta();

        let (final_reply, hit_max_rounds) = loop_res?;

        Ok(TurnOutcome {
            session_id: self.session_id.clone(),
            reply: final_reply,
            turns_total: self.meta.turn,
            input_tokens: self.meta.input_tokens,
            output_tokens: self.meta.output_tokens,
            last_context_tokens: self.meta.last_context_tokens,
            transcript_edits: self.meta.transcript_edits,
            hit_max_rounds,
        })
    }

    /// Estimate current active context tokens for edge-of-window compaction checks.
    fn estimate_current_context_tokens(&self) -> u64 {
        let est = (estimate_str_tokens(&self.effective_instructions())
            + estimate_items_tokens(&self.items)) as u64;
        self.meta.last_context_tokens.max(est)
    }

    /// Perform opt-in manual `/compact` using FreeHand-aligned rolling chunked summarization.
    pub async fn compact_now(&mut self, keep_recent_tokens: Option<usize>) -> Result<String> {
        let _lock = try_lock_session(&self.session_dir)?;
        let Some(summary_msg) = self
            .compact_context_inner(
                keep_recent_tokens,
                "manual",
                &CancellationToken::new(),
                &mut |_| {},
            )
            .await?
        else {
            bail!("not enough conversation history to compact cleanly");
        };
        Ok(summary_msg)
    }

    /// Core FreeHand-aligned compaction routine shared by manual `/compact`,
    /// edge-of-window fallback, and server-overflow auto-recovery:
    /// - Splits history with `prepare_compaction()` (tool-pair & split-turn safe).
    /// - Serializes history skipping `reasoning` & `[harness]` items and truncating large tool outputs.
    /// - Automatically chunks oversized histories into chronological rolling summaries bounded by
    ///   60% of `context_window` so even already-overflowed sessions compact cleanly.
    /// - Preserves any concurrent `transcript.json` edit, archives the pre-compaction transcript
    ///   to `log/outputs/compaction-t<NNN>-<hex8>.json`, strips stale `reasoning` from `kept_recent`,
    ///   and refreshes `meta.last_context_tokens`.
    async fn compact_context_inner(
        &mut self,
        keep_recent_tokens: Option<usize>,
        reason: &str,
        cancel: &CancellationToken,
        on_event: &mut impl FnMut(FreehandEvent),
    ) -> Result<Option<String>> {
        let plan = match keep_recent_tokens {
            Some(keep) => prepare_compaction(&self.items, keep),
            None if reason == "overflow" => prepare_compaction(&self.items, DEFAULT_KEEP_RECENT_TOKENS)
                .or_else(|| prepare_compaction(&self.items, 4_000))
                .or_else(|| prepare_compaction(&self.items, 0)),
            None => prepare_compaction(&self.items, DEFAULT_KEEP_RECENT_TOKENS),
        };
        let Some(plan) = plan else {
            return Ok(None);
        };

        let original_items = self.items.clone();
        let original_sha = self.transcript_sha.clone();
        let tokens_before_est = estimate_items_tokens(&original_items);
        let tokens_before_display = self.meta.last_context_tokens.max(tokens_before_est as u64);

        let system_prompt = compaction_system_prompt();
        let budget = compaction_input_budget_tokens(self.endpoint.context_window);
        let mut parts: Vec<String> = Vec::new();
        let mut total_chunks: usize = 0;

        if !plan.history_to_summarize.is_empty() {
            let chunks = chunk_items_for_budget(&plan.history_to_summarize, budget);
            let mut rolling = plan.previous_summary.clone();
            for chunk in chunks {
                if cancel.is_cancelled() {
                    bail!("cancelled by user");
                }
                let prompt = build_compaction_prompt(&chunk, &rolling, false, budget);
                let req_items = vec![user_text_item(&prompt)];
                let resp = self
                    .send_responses_request(
                        &system_prompt,
                        &req_items,
                        false,
                        cancel,
                        &mut |_| {},
                    )
                    .await
                    .map_err(ApiCallError::into_anyhow)?;
                let text = resp.assistant_text.trim().to_string();
                if text.is_empty() {
                    bail!("compaction model returned an empty summary");
                }
                rolling = text;
                total_chunks += 1;
            }
            if !rolling.trim().is_empty() {
                parts.push(rolling);
            }
        } else if !plan.previous_summary.trim().is_empty() {
            parts.push(plan.previous_summary.trim().to_string());
        }

        if !plan.split_prefix.is_empty() {
            let chunks = chunk_items_for_budget(&plan.split_prefix, budget);
            let mut rolling = String::new();
            for chunk in chunks {
                if cancel.is_cancelled() {
                    bail!("cancelled by user");
                }
                let prompt = build_compaction_prompt(&chunk, &rolling, true, budget);
                let req_items = vec![user_text_item(&prompt)];
                let resp = self
                    .send_responses_request(
                        &system_prompt,
                        &req_items,
                        false,
                        cancel,
                        &mut |_| {},
                    )
                    .await
                    .map_err(ApiCallError::into_anyhow)?;
                let text = resp.assistant_text.trim().to_string();
                if text.is_empty() {
                    bail!("compaction model returned an empty split-turn summary");
                }
                rolling = text;
                total_chunks += 1;
            }
            if !rolling.trim().is_empty() {
                parts.push(format!("## Current Task (Early Messages)\n{rolling}"));
            }
        }

        let summary = parts.join("\n\n");
        if summary.trim().is_empty() {
            bail!("compaction model returned an empty summary");
        }

        // Guard against concurrent external edits to `transcript.json` while summarizing.
        if let Ok(raw) = fs::read_to_string(self.transcript_path()) {
            let disk_sha = sha256_hex(raw.as_bytes());
            if !original_sha.is_empty() && disk_sha != original_sha {
                self.load_transcript_if_edited("during compaction", on_event);
                let msg = "the transcript changed while summarizing; kept the newer edit";
                let _ = append_journal_event(
                    &self.session_dir,
                    &json!({
                        "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                        "turn": self.meta.turn,
                        "kind": "compaction_failed",
                        "reason": reason,
                        "error": msg,
                    }),
                );
                if reason == "manual" {
                    bail!("{msg}");
                }
                return Ok(None);
            }
        }

        let replacement = assemble_compacted_items(&summary, &plan.kept_recent);
        let tokens_after_est = estimate_items_tokens(&replacement);
        if tokens_after_est >= tokens_before_est && reason != "manual" {
            let msg = "the summary would not reduce the context";
            let _ = append_journal_event(
                &self.session_dir,
                &json!({
                    "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                    "turn": self.meta.turn,
                    "kind": "compaction_failed",
                    "reason": reason,
                    "error": msg,
                }),
            );
            return Ok(None);
        }

        // Archive the pre-compaction transcript before overwriting `transcript.json`.
        let out_dir = self.session_dir.join("log").join("outputs");
        let _ = fs::create_dir_all(&out_dir);
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let archive_path =
            out_dir.join(format!("compaction-t{:04}-{short_id}.json", self.meta.turn));
        let _ = atomic_write_json(&archive_path, &json!({ "items": original_items }));

        let before_count = original_items.len();
        self.items = replacement;
        self.meta.last_context_tokens = tokens_after_est as u64;
        // Compaction is harness-authored (with pre-compaction history archived above);
        // promote it to `transcript.last_good.json` and clear `edited_pending` so an
        // unrelated subsequent HTTP 400 cannot roll back to a pre-compaction overflowing transcript.
        self.edited_pending = false;
        self.save_transcript(true)?;
        self.save_meta()?;

        let _ = append_journal_event(
            &self.session_dir,
            &json!({
                "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                "turn": self.meta.turn,
                "kind": "compaction",
                "reason": reason,
                "tokens_before": tokens_before_display,
                "estimated_tokens_after": tokens_after_est,
                "items_before": before_count,
                "items_after": self.items.len(),
                "chunks": total_chunks,
                "archive": archive_path.to_string_lossy(),
            }),
        );

        let msg = format!(
            "Compacted transcript ({reason}): {} -> {} items (~{} -> ~{} tokens)",
            before_count,
            self.items.len(),
            format_compact_tokens(tokens_before_display),
            format_compact_tokens(tokens_after_est as u64),
        );
        if reason != "manual" {
            on_event(FreehandEvent::HarnessNote(format!("[harness] {msg}")));
        }
        Ok(Some(msg))
    }

    /// Rewind workspace files (via external `git` snapshots) AND conversation transcript
    /// back to user message `target_user_index` (1-indexed; `None` = latest checkpoint).
    pub fn rewind(&mut self, target_user_index: Option<usize>) -> Result<RewindSummary> {
        self.rewind_with_mode(target_user_index, crate::session::RewindMode::All)
    }

    /// Rewind obeying `RewindMode`:
    /// - `All`: restore both workspace files and conversation transcript
    /// - `ConversationOnly`: truncate `transcript.json` & `messages.json` only; leave files untouched
    /// - `FilesOnly`: restore workspace files via `snapshots.git` only; leave transcript untouched
    pub fn rewind_with_mode(
        &mut self,
        target_user_index: Option<usize>,
        mode: crate::session::RewindMode,
    ) -> Result<RewindSummary> {
        let _lock = try_lock_session(&self.session_dir)?;
        let do_files = matches!(
            mode,
            crate::session::RewindMode::All | crate::session::RewindMode::FilesOnly
        );
        let do_conv = matches!(
            mode,
            crate::session::RewindMode::All | crate::session::RewindMode::ConversationOnly
        );

        let msgs = read_messages(&self.session_dir);
        let target_1 = match target_user_index {
            Some(idx) if idx >= 1 => idx,
            _ => msgs.len().max(1),
        };
        let target_commit = msgs
            .get(target_1.saturating_sub(1))
            .and_then(|m| m.commit.clone());

        let summary = if do_files {
            if let Some(ref sha) = target_commit {
                self.snapshots.rewind_to_commit(sha)?
            } else {
                self.snapshots.rewind_to(target_user_index)?
            }
        } else {
            RewindSummary {
                target_commit: target_commit.clone().unwrap_or_default(),
                target_user_index: target_1,
                restored_files: 0,
                removed_files: 0,
                reverted_paths: Vec::new(),
            }
        };

        let keep_users = target_1.saturating_sub(1);
        if do_conv {
            self.items = truncate_items_to_user_count(&self.items, keep_users);
            let mut msgs_mut = msgs;
            msgs_mut.truncate(keep_users);
            atomic_write_json(&self.session_dir.join("messages.json"), &msgs_mut)?;
            // Keep snapshots.json aligned when ConversationOnly truncates without file restore.
            if !do_files {
                let _ = self
                    .snapshots
                    .truncate_from(target_commit.as_deref(), keep_users);
            }
            self.edited_pending = false;
            self.save_transcript(true)?;
            self.save_meta()?;
        }

        let _ = append_journal_event(
            &self.session_dir,
            &json!({
                "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                "turn": self.meta.turn,
                "kind": "rewind",
                "mode": format!("{mode:?}"),
                "users": keep_users,
                "commit": summary.target_commit,
                "restored_files": summary.restored_files,
                "removed_files": summary.removed_files,
            }),
        );
        Ok(summary)
    }

    async fn call_model_with_rollback(
        &mut self,
        current_user_input: Option<&str>,
        already_compacted: bool,
        cancel: &CancellationToken,
        on_event: &mut impl FnMut(FreehandEvent),
    ) -> Result<ApiResponse> {
        let instructions = self.effective_instructions();
        match self
            .send_responses_request(&instructions, &self.items.clone(), true, cancel, on_event)
            .await
        {
            Ok(resp) => Ok(resp),
            // FreeHand overflow recovery runs before `transcript.last_good.json` rollback:
            // if the provider rejected the prompt for exceeding the context window, compact
            // once and retry the model call seamlessly.
            Err(err) if err.is_context_overflow() && !already_compacted => {
                match self
                    .compact_context_inner(None, "overflow", cancel, on_event)
                    .await
                {
                    Ok(Some(_)) => self
                        .send_responses_request(
                            &instructions,
                            &self.items.clone(),
                            true,
                            cancel,
                            on_event,
                        )
                        .await
                        .map_err(ApiCallError::into_anyhow),
                    Ok(None) => Err(err.into_anyhow()),
                    Err(compact_err) => {
                        let _ = append_journal_event(
                            &self.session_dir,
                            &json!({
                                "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                                "turn": self.meta.turn,
                                "kind": "compaction_failed",
                                "reason": "overflow",
                                "error": compact_err.to_string(),
                            }),
                        );
                        Err(err.into_anyhow())
                    }
                }
            }
            Err(err) if self.edited_pending && err.is_bad_request() && self.last_good_path().is_file() => {
                let reason = err.into_anyhow().to_string();
                let raw = fs::read_to_string(self.last_good_path())?;
                let last_good = parse_transcript_items(&raw)?;
                let note = format!(
                    "[harness] the API rejected your edited transcript ({reason}); restored transcript.last_good.json."
                );
                let truncated_reason: String = reason.chars().take(1500).collect();
                let _ = append_journal_event(
                    &self.session_dir,
                    &json!({
                        "ts": Utc::now().timestamp_millis() as f64 / 1000.0,
                        "turn": self.meta.turn,
                        "kind": "transcript_revert",
                        "error": truncated_reason,
                    }),
                );
                self.items =
                    merge_rollback_items(last_good, &self.items, current_user_input, &note);
                self.edited_pending = false;
                on_event(FreehandEvent::HarnessNote(note));
                self.save_transcript(true)?;
                self.send_responses_request(&instructions, &self.items.clone(), true, cancel, on_event)
                    .await
                    .map_err(ApiCallError::into_anyhow)
            }
            Err(err) => Err(err.into_anyhow()),
        }
    }

    async fn send_responses_request(
        &mut self,
        instructions: &str,
        items: &[Value],
        include_bash_tool: bool,
        cancel: &CancellationToken,
        on_event: &mut impl FnMut(FreehandEvent),
    ) -> std::result::Result<ApiResponse, ApiCallError> {
        let mut bearer = self
            .endpoint
            .resolve_bearer_async()
            .await
            .map_err(ApiCallError::non_retryable_transport)?;
        let mut refreshed_auth = false;

        let max_retries = xai_grok_sampler::resolve_max_retries(self.endpoint.max_retries);
        let rate_limit_threshold = self
            .endpoint
            .rate_limit_retry_threshold
            .unwrap_or(xai_grok_sampler::RATE_LIMIT_RETRY_THRESHOLD);
        let mut rate_limit_retries: u32 = 0;
        let mut transient_retries: u32 = 0;

        loop {
            let res = self
                .send_responses_with_stream_fallback(
                    instructions,
                    items,
                    include_bash_tool,
                    bearer.as_deref(),
                    cancel,
                    on_event,
                )
                .await;

            match res {
                Ok(resp) => return Ok(resp),
                Err(err)
                    if !refreshed_auth
                        && err.is_unauthorized()
                        && self.endpoint.auth_provider.is_some() =>
                {
                    refreshed_auth = true;
                    let rejected = bearer.as_deref().unwrap_or("");
                    if let Some(fresh) = self.endpoint.recover_rejected_bearer(rejected).await {
                        bearer = Some(fresh);
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => {
                    if max_retries == 0 {
                        return Err(err);
                    }
                    let Some((is_rate_limited, is_transport, retry_after_secs, summary)) =
                        err.retry_class()
                    else {
                        return Err(err);
                    };

                    let (next_attempt, max_display, backoff) = if is_rate_limited {
                        let next = rate_limit_retries + 1;
                        if next >= rate_limit_threshold {
                            return Err(err);
                        }
                        rate_limit_retries = next;
                        let delay = retry_after_secs
                            .map(Duration::from_secs)
                            .unwrap_or_else(|| xai_grok_sampler::retry_backoff_with_jitter(next));
                        (next, rate_limit_threshold.saturating_sub(1), delay)
                    } else {
                        let next = transient_retries + 1;
                        if next >= max_retries {
                            return Err(err);
                        }
                        transient_retries = next;
                        let delay = if next == 1 && is_transport {
                            xai_grok_sampler::jitter_backoff(
                                xai_grok_sampler::TRANSPORT_REBUILD_BACKOFF,
                            )
                        } else {
                            xai_grok_sampler::retry_after_or_backoff(next, retry_after_secs)
                        };
                        (next, max_retries.saturating_sub(1), delay)
                    };

                    let wait_label = if backoff.as_secs() >= 1 {
                        format!("{}s", backoff.as_secs())
                    } else {
                        format!("{}ms", backoff.as_millis())
                    };
                    on_event(FreehandEvent::HarnessNote(format!(
                        "[harness] {summary}; retrying in {wait_label} ({next_attempt}/{max_display})…"
                    )));

                    tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(ApiCallError::cancelled());
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                }
            }
        }
    }

    async fn send_responses_with_stream_fallback(
        &mut self,
        instructions: &str,
        items: &[Value],
        include_bash_tool: bool,
        bearer: Option<&str>,
        cancel: &CancellationToken,
        on_event: &mut impl FnMut(FreehandEvent),
    ) -> std::result::Result<ApiResponse, ApiCallError> {
        let want_stream = !self.streaming_disabled;
        match self
            .send_responses_once(
                instructions,
                items,
                include_bash_tool,
                want_stream,
                bearer,
                cancel,
                on_event,
            )
            .await
        {
            Ok(resp) => Ok(resp),
            Err(err) if want_stream && err.is_streaming_disabled() => {
                self.streaming_disabled = true;
                self.send_responses_once(
                    instructions,
                    items,
                    include_bash_tool,
                    false,
                    bearer,
                    cancel,
                    on_event,
                )
                .await
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_responses_once(
        &self,
        instructions: &str,
        items: &[Value],
        include_bash_tool: bool,
        stream: bool,
        bearer: Option<&str>,
        cancel: &CancellationToken,
        on_event: &mut impl FnMut(FreehandEvent),
    ) -> std::result::Result<ApiResponse, ApiCallError> {
        let url = format!("{}/responses", self.endpoint.base_url.trim_end_matches('/'));
        let mut body = json!({
            "model": self.endpoint.model,
            "instructions": instructions,
            "input": items,
            "stream": stream,
            "store": false,
            "prompt_cache_key": self.session_id,
        });
        if include_bash_tool {
            body["tools"] = if let Some(ref tk) = self.toolkit {
                json!(tk.responses_tool_schemas())
            } else {
                json!([bash_tool_schema()])
            };
        }
        if let Some(ref effort) = self.endpoint.reasoning_effort
            && !effort.trim().is_empty()
        {
            let trimmed = effort.trim();
            if trimmed.eq_ignore_ascii_case("none") {
                body["reasoning"] = json!({ "effort": trimmed });
            } else {
                body["reasoning"] = json!({
                    "effort": trimmed,
                    "summary": "concise",
                });
            }
        }

        let mut req = self
            .http
            .post(&url)
            .header(
                reqwest::header::USER_AGENT,
                format!("prong/{} ({}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH),
            )
            .json(&body);
        if stream {
            req = req.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        if let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        for (k, v) in &self.endpoint.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }

        let stream_start_ms = Utc::now().timestamp_millis();
        let resp = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(ApiCallError::cancelled());
            }
            r = req.send() => {
                r.map_err(|e| {
                    let retryable = xai_grok_sampling_types::error::is_retryable_reqwest(&e);
                    ApiCallError::Transport {
                        err: anyhow::anyhow!("HTTP request to {url} failed: {e}"),
                        retryable,
                        cancelled: false,
                        partial_output: false,
                    }
                })?
            }
        };

        let status = resp.status();
        let header_retry_after = extract_retry_after_header(resp.headers());
        let should_retry = extract_should_retry_header(resp.headers());
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let retry_after_secs = header_retry_after
                .or_else(|| xai_grok_sampler::extract_retry_after_from_body(&text));
            let clean_msg =
                xai_grok_sampling_types::user_facing_api_error_message(status, text.as_bytes());
            let mut body = if clean_msg.trim().is_empty() {
                text
            } else {
                clean_msg
            };
            if xai_grok_sampling_types::is_context_length_error(&body)
                && !body.contains("/compact")
            {
                body.push_str(" Run /compact to free context.");
            }
            return Err(ApiCallError::Http {
                status: status.as_u16(),
                body,
                retry_after_secs,
                should_retry,
            });
        }

        if !stream {
            let text = resp
                .text()
                .await
                .map_err(|e| ApiCallError::retryable_transport(e.into(), false))?;
            let val: Value = serde_json::from_str(&text).map_err(|e| {
                ApiCallError::non_retryable_transport(anyhow::anyhow!("invalid JSON response: {e}"))
            })?;
            let parsed = parse_responses_object(&val);
            if !parsed.assistant_text.is_empty() {
                on_event(FreehandEvent::TextDelta(parsed.assistant_text.clone()));
            }
            return Ok(parsed);
        }

        // Parse Server-Sent Events (SSE) stream for OpenAI Responses API.
        // Buffer raw bytes until `b'\n'` so multi-byte UTF-8 sequences split across
        // TCP chunks are never corrupted into U+FFFD.
        let mut byte_stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut completed_response: Option<Value> = None;
        let mut fallback_items: Vec<Value> = Vec::new();

        while let Some(chunk) = tokio::select! {
            _ = cancel.cancelled() => {
                return Err(ApiCallError::cancelled());
            }
            c = byte_stream.next() => c,
        } {
            let had_partial = !streamed_text.is_empty() || !streamed_reasoning.is_empty();
            let bytes = chunk
                .map_err(|e| ApiCallError::retryable_transport(e.into(), had_partial))?;
            buf.extend_from_slice(&bytes);
            while let Some(idx) = buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buf.drain(..=idx).collect();
                process_sse_line(
                    &line_bytes,
                    stream_start_ms,
                    &mut streamed_text,
                    &mut streamed_reasoning,
                    &mut fallback_items,
                    &mut completed_response,
                    on_event,
                )?;
            }
        }
        // Flush any final SSE event if the stream closed without a trailing newline.
        if !buf.is_empty() {
            process_sse_line(
                &buf,
                stream_start_ms,
                &mut streamed_text,
                &mut streamed_reasoning,
                &mut fallback_items,
                &mut completed_response,
                on_event,
            )?;
        }

        if let Some(final_obj) = completed_response {
            let mut parsed = parse_responses_object(&final_obj);
            if parsed.assistant_text.is_empty() && !streamed_text.is_empty() {
                parsed.assistant_text = streamed_text;
            }
            if parsed.reasoning_text.is_empty() && !streamed_reasoning.is_empty() {
                parsed.reasoning_text = streamed_reasoning;
            }
            Ok(parsed)
        } else if fallback_items.is_empty()
            && streamed_text.is_empty()
            && streamed_reasoning.is_empty()
        {
            Err(ApiCallError::Stream {
                message: "empty response from model (SSE stream ended without output)".into(),
                partial_output: false,
            })
        } else {
            if fallback_items.is_empty() && !streamed_text.is_empty() {
                fallback_items.push(json!({
                    "role": "assistant",
                    "content": streamed_text
                }));
            }
            Ok(ApiResponse {
                output_items: fallback_items,
                assistant_text: streamed_text,
                reasoning_text: streamed_reasoning,
                input_tokens: 0,
                cached_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
                incomplete_details: None,
            })
        }
    }

    async fn execute_bash(
        &self,
        command: &str,
        timeout_s: u64,
        call_num: usize,
        cancel: &CancellationToken,
    ) -> BashExecResult {
        if command.trim().is_empty() {
            return BashExecResult {
                exit_code: 2,
                killed: false,
                duration_s: 0.0,
                chars: 0,
                output_path: None,
                rendered: "error: empty bash command".to_string(),
            };
        }
        let started = Instant::now();
        let child = match TokioCommand::new("bash")
            .arg("-c")
            .arg(command)
            .current_dir(&self.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                return BashExecResult {
                    exit_code: 127,
                    killed: false,
                    duration_s: 0.0,
                    chars: 0,
                    output_path: None,
                    rendered: format!("failed to spawn bash: {err}"),
                };
            }
        };

        let wait_fut = child.wait_with_output();
        let output = tokio::select! {
            _ = cancel.cancelled() => {
                let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                return BashExecResult {
                    exit_code: 130,
                    killed: true,
                    duration_s: dur,
                    chars: 0,
                    output_path: None,
                    rendered: "[harness] bash command cancelled by user".to_string(),
                };
            }
            res = tokio::time::timeout(Duration::from_secs(timeout_s), wait_fut) => {
                match res {
                    Ok(Ok(out)) => out,
                    Ok(Err(err)) => {
                        let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                        return BashExecResult {
                            exit_code: 1,
                            killed: false,
                            duration_s: dur,
                            chars: 0,
                            output_path: None,
                            rendered: format!("bash wait error: {err}"),
                        };
                    }
                    Err(_) => {
                        let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                        return BashExecResult {
                            exit_code: 124,
                            killed: true,
                            duration_s: dur,
                            chars: 0,
                            output_path: None,
                            rendered: format!("[harness] bash command timed out after {timeout_s}s"),
                        };
                    }
                }
            }
        };

        let duration_s = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let exit_code = output.status.code().unwrap_or(-1);
        let mut combined = String::new();
        combined.push_str(&String::from_utf8_lossy(&output.stdout));
        if !output.stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        let chars = combined.len();

        // Always persist full output to `log/outputs/t<NNN>_c<k>.txt` prefixed with `$ <cmd>\n`
        // (matching upstream FreeHand `agent.py::tool_bash`) so `journal.jsonl` and `export` stay
        // 100% lossless even after `transcript.json` edits or `/compact`.
        let out_dir = self.session_dir.join("log").join("outputs");
        let _ = fs::create_dir_all(&out_dir);
        let outfile = out_dir.join(format!("t{:03}_c{call_num}.txt", self.meta.turn));
        let persisted_path = if fs::write(&outfile, format!("$ {command}\n{combined}")).is_ok() {
            Some(outfile.clone())
        } else {
            None
        };

        if combined.len() > MAX_INLINE_TOOL_OUTPUT_BYTES {
            let head: String = combined.chars().take(12_000).collect();
            let tail: String = combined
                .chars()
                .rev()
                .take(8_000)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            combined = format!(
                "{head}\n\n... [truncated {} bytes; full output saved at {}] ...\n\n{tail}",
                combined.len(),
                outfile.display()
            );
        }

        let formatted = if exit_code == 0 {
            if combined.is_empty() {
                "(no output, exit code 0)".to_string()
            } else {
                combined
            }
        } else {
            format!("{combined}\n[exit code: {exit_code}]")
        };
        BashExecResult {
            exit_code,
            killed: false,
            duration_s,
            chars,
            output_path: persisted_path,
            rendered: formatted,
        }
    }
}

/// Format token counts compactly for the `[harness]` meter (`59`, `6.6k`, `256k`, `1.05M`).
pub fn format_compact_tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    if n < 999_950 {
        let k = n as f64 / 1_000.0;
        let s = format!("{k:.1}");
        return format!("{}k", s.strip_suffix(".0").unwrap_or(&s));
    }
    let m = n as f64 / 1_000_000.0;
    let s = format!("{m:.2}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}M")
}

/// Format elapsed seconds compactly for the `[harness]` meter (`1.8s`, `2m19s`, `1h2m5s`).
pub fn format_compact_elapsed(secs: f64) -> String {
    let clamped = secs.max(0.0);
    if clamped < 59.95 {
        return format!("{clamped:.1}s");
    }
    let total = clamped.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}h{m}m{s}s")
    } else {
        format!("{m}m{s}s")
    }
}

fn process_sse_line(
    line_bytes: &[u8],
    stream_start_ms: i64,
    streamed_text: &mut String,
    streamed_reasoning: &mut String,
    fallback_items: &mut Vec<Value>,
    completed_response: &mut Option<Value>,
    on_event: &mut impl FnMut(FreehandEvent),
) -> std::result::Result<(), ApiCallError> {
    let line = String::from_utf8_lossy(line_bytes);
    let trimmed = line.trim();
    let Some(data) = trimmed.strip_prefix("data:") else {
        return Ok(());
    };
    let payload = data.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return Ok(());
    }
    let Ok(ev) = serde_json::from_str::<Value>(payload) else {
        return Ok(());
    };
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    match ev_type {
        "response.output_text.delta" => {
            if let Some(delta) = ev.get("delta").and_then(Value::as_str) {
                streamed_text.push_str(delta);
                on_event(FreehandEvent::TextDelta(delta.to_string()));
            }
        }
        "response.reasoning_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning.delta" => {
            if let Some(delta) = ev.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                streamed_reasoning.push_str(delta);
                on_event(FreehandEvent::ReasoningDelta {
                    delta: delta.to_string(),
                    stream_start_ms,
                });
            }
        }
        "response.output_item.done" => {
            if let Some(item) = ev.get("item") {
                fallback_items.push(item.clone());
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(r) = ev.get("response") {
                *completed_response = Some(r.clone());
            }
        }
        "response.failed" | "error" => {
            let err_obj = ev
                .get("error")
                .or_else(|| ev.get("response").and_then(|r| r.get("error")));
            let raw_code = err_obj
                .and_then(|e| e.get("code").or_else(|| e.get("type")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_msg = err_obj
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            // Format a concise single-line message matching `--grok` (`code: message`), never
            // dumping the full echoed `response.tools` / `response.instructions` JSON (~20 KB).
            let mut concise = match (raw_code, raw_msg) {
                (Some(code), Some(msg)) => format!("{code}: {msg}"),
                (None, Some(msg)) => msg.to_string(),
                (Some(code), None) => code.to_string(),
                (None, None) => {
                    let raw = ev.to_string();
                    match raw.char_indices().nth(512) {
                        Some((idx, _)) => format!("{}…", &raw[..idx]),
                        None => raw,
                    }
                }
            };
            let err_code = raw_code.unwrap_or("").to_ascii_lowercase();
            let msg_lower = concise.to_ascii_lowercase();
            if err_code.contains("rate_limit") || msg_lower.contains("rate limit") {
                return Err(ApiCallError::Http {
                    status: 429,
                    retry_after_secs: xai_grok_sampler::extract_retry_after_from_body(&concise),
                    should_retry: None,
                    body: concise,
                });
            }
            let is_context_overflow = xai_grok_sampling_types::is_context_length_error(&concise);
            if is_context_overflow && !concise.contains("/compact") {
                concise.push_str(" Run /compact to free context.");
            }
            if err_code.contains("invalid_request")
                || err_code.contains("invalid_prompt")
                || err_code.contains("bad_request")
                || is_context_overflow
            {
                return Err(ApiCallError::Http {
                    status: 400,
                    retry_after_secs: None,
                    should_retry: None,
                    body: concise,
                });
            }
            return Err(ApiCallError::Stream {
                message: concise,
                partial_output: !streamed_text.is_empty() || !streamed_reasoning.is_empty(),
            });
        }
        _ => {}
    }
    Ok(())
}

/// Recover the highest previously recorded turn number from `log/outputs/t<N>_c<M>.txt` and
/// `log/journal.jsonl` when `.state/meta.json` is missing or unreadable, preventing new spilled
/// command outputs from overwriting prior files and keeping turn numbering monotonic
/// (aligned with upstream FreeHand #676).
pub fn recover_last_turn(session_dir: &Path) -> u64 {
    let mut last: u64 = 0;
    let out_dir = session_dir.join("log").join("outputs");
    if let Ok(rd) = fs::read_dir(&out_dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(rest) = name.strip_prefix('t')
                && let Some((turn_part, suffix)) = rest.split_once("_c")
                && let Some(call_part) = suffix.strip_suffix(".txt")
                && !turn_part.is_empty()
                && !call_part.is_empty()
                && call_part.bytes().all(|b| b.is_ascii_digit())
                && let Ok(t) = turn_part.parse::<u64>()
            {
                last = last.max(t);
            }
        }
    }
    let journal = session_dir.join("log").join("journal.jsonl");
    if let Ok(raw) = fs::read_to_string(&journal) {
        for line in raw.lines() {
            if let Ok(val) = serde_json::from_str::<Value>(line)
                && let Some(t) = val.get("turn").and_then(Value::as_u64)
            {
                last = last.max(t);
            }
        }
    }
    last
}

/// Merge `last_good` transcript on HTTP 400 rollback while preserving:
/// 1. Any `function_call_output` from `current_items` matching dangling `function_call` IDs in `last_good`
///    (mid-turn bash edit rejected by API — avoids a second 400 for missing tool output).
/// 2. The current turn's `user_input` if `last_good` predates it (between-turns edit rejected on new prompt).
pub fn merge_rollback_items(
    mut last_good: Vec<Value>,
    current_items: &[Value],
    current_user_input: Option<&str>,
    harness_note: &str,
) -> Vec<Value> {
    let mut open_calls: Vec<String> = Vec::new();
    for item in &last_good {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "function_call"
            && let Some(id) = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
        {
            open_calls.push(id.to_string());
        } else if kind == "function_call_output"
            && let Some(id) = item.get("call_id").and_then(Value::as_str)
        {
            open_calls.retain(|c| c != id);
        }
    }

    if !open_calls.is_empty() {
        for call_id in open_calls {
            if let Some(out_item) = current_items.iter().rev().find(|it| {
                it.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && it.get("call_id").and_then(Value::as_str) == Some(call_id.as_str())
            }) {
                last_good.push(out_item.clone());
            } else {
                last_good.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": "[harness] tool output unavailable after transcript rollback"
                }));
            }
        }
    }

    if let Some(prompt) = current_user_input {
        let already_last = last_good
            .iter()
            .rev()
            .find(|it| crate::freehand::store::is_real_user_message(it))
            .is_some_and(|it| extract_item_text(it) == prompt);
        if !already_last {
            last_good.push(user_text_item(prompt));
        }
    }

    last_good.push(user_text_item(harness_note));
    last_good
}

fn user_text_item(text: &str) -> Value {
    json!({
        "role": "user",
        "content": [{
            "type": "input_text",
            "text": text,
        }]
    })
}

fn bash_tool_schema() -> Value {
    json!({
        "type": "function",
        "name": "bash",
        "description": "Execute a shell command in the working directory via bash -c.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The bash command to execute."
                },
                "timeout_s": {
                    "type": "integer",
                    "description": "Optional timeout in seconds (default 120)."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }
    })
}

fn parse_responses_object(val: &Value) -> ApiResponse {
    let output_arr = val
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut clean_items = Vec::with_capacity(output_arr.len());
    let mut text_parts = Vec::new();
    let mut reasoning_parts = Vec::new();
    for item in output_arr {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "message" || item.get("role").and_then(Value::as_str) == Some("assistant") {
            let txt = extract_item_text(&item);
            if !txt.is_empty() {
                text_parts.push(txt.clone());
                clean_items.push(json!({
                    "role": "assistant",
                    "content": txt
                }));
            }
        } else if kind == "reasoning" {
            for key in ["summary", "content"] {
                if let Some(arr) = item.get(key).and_then(Value::as_array) {
                    for part in arr {
                        if let Some(t) = part.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            reasoning_parts.push(t.to_string());
                        }
                    }
                }
            }
        } else if kind == "function_call" {
            clean_items.push(json!({
                "type": "function_call",
                "call_id": item.get("call_id").or_else(|| item.get("id")).cloned().unwrap_or_else(|| json!("call_0")),
                "name": item.get("name").cloned().unwrap_or_else(|| json!("bash")),
                "arguments": item.get("arguments").cloned().unwrap_or_else(|| json!("{}")),
            }));
        }
    }

    let assistant_text = if text_parts.is_empty() {
        val.get("output_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        text_parts.join("\n")
    };
    let reasoning_text = reasoning_parts.join("\n");

    let usage = val.get("usage");
    let input_tokens = usage
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = usage
        .and_then(|u| {
            u.get("input_tokens_details")
                .or_else(|| u.get("prompt_tokens_details"))
        })
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .and_then(|u| {
            u.get("output_tokens_details")
                .or_else(|| u.get("completion_tokens_details"))
        })
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .and_then(|u| u.get("total_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(input_tokens + output_tokens);
    let incomplete_details = val
        .get("incomplete_details")
        .filter(|v| !v.is_null())
        .cloned();

    ApiResponse {
        output_items: clean_items,
        assistant_text,
        reasoning_text,
        input_tokens,
        cached_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        incomplete_details,
    }
}

/// Per-session compatibility hints learned lazily by [`call_responses_classifier_query`]
/// so unsupported parameters (`json_schema`, `reasoning.effort`, `stream`) are only probed once
/// per `(base_url, model)` instead of wasting a round-trip on every tool review.
#[derive(Debug, Clone)]
pub struct ClassifierQueryHints {
    pub json_schema_supported: bool,
    pub reasoning_effort_supported: bool,
    pub streaming_supported: bool,
}

impl Default for ClassifierQueryHints {
    fn default() -> Self {
        Self {
            json_schema_supported: true,
            reasoning_effort_supported: true,
            streaming_supported: true,
        }
    }
}

/// OpenAI Responses API side-query used by Prong's Auto-review LLM permission classifier.
/// Mirrors `--grok`'s `conversation_collect`: streams SSE (`stream: true`, `Accept: text/event-stream`)
/// with a stable `prompt_cache_key` and `low` reasoning effort for sticky fast routing and KV-cache
/// hits, while gracefully falling back and remembering endpoint compatibility hints on HTTP 400/422.
pub async fn call_responses_classifier_query(
    http: &reqwest::Client,
    endpoint: &FreehandEndpointConfig,
    messages: &[xai_grok_workspace::permission::ClassifierMessage],
    json_schema: &Value,
    reasoning_effort: Option<&str>,
    prompt_cache_key: Option<&str>,
    hints: &mut ClassifierQueryHints,
) -> Result<String> {
    use xai_grok_workspace::permission::ClassifierMessageRole;

    let mut sys_parts = Vec::new();
    let mut input_items = Vec::new();
    for m in messages {
        match m.role {
            ClassifierMessageRole::System => sys_parts.push(m.text.as_str()),
            ClassifierMessageRole::User => input_items.push(user_text_item(&m.text)),
        }
    }
    let instructions = sys_parts.join("\n\n");
    let url = format!("{}/responses", endpoint.base_url.trim_end_matches('/'));

    let mut active_bearer = endpoint.resolve_bearer_async().await?;

    let send_once = |with_schema: bool, with_effort: bool, want_stream: bool, token: Option<&str>| {
        let mut body = json!({
            "model": endpoint.model,
            "instructions": instructions,
            "input": input_items,
            "stream": want_stream,
            "store": false,
        });
        if let Some(key) = prompt_cache_key.map(str::trim).filter(|s| !s.is_empty()) {
            body["prompt_cache_key"] = json!(key);
        }
        if with_effort
            && let Some(eff) = reasoning_effort.map(str::trim).filter(|s| !s.is_empty())
        {
            body["reasoning"] = json!({ "effort": eff });
        }
        if with_schema {
            body["text"] = json!({
                "format": {
                    "type": "json_schema",
                    "name": "permission_classifier_output",
                    "strict": true,
                    "schema": json_schema,
                }
            });
        }
        let mut req = http
            .post(&url)
            .header(
                reqwest::header::USER_AGENT,
                format!(
                    "prong/{} ({}; {})",
                    env!("CARGO_PKG_VERSION"),
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
            )
            .json(&body);
        if want_stream {
            req = req.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        if let Some(tok) = token {
            req = req.bearer_auth(tok);
        }
        for (k, v) in &endpoint.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req
    };

    let mut use_schema = hints.json_schema_supported;
    let mut use_effort = hints.reasoning_effort_supported && reasoning_effort.is_some();
    let mut use_stream = hints.streaming_supported;
    let mut refreshed_auth = false;

    let max_retries = xai_grok_sampler::resolve_max_retries(endpoint.max_retries);
    let rate_limit_threshold = endpoint
        .rate_limit_retry_threshold
        .unwrap_or(xai_grok_sampler::RATE_LIMIT_RETRY_THRESHOLD);
    let mut rate_limit_retries: u32 = 0;
    let mut transient_retries: u32 = 0;

    loop {
        let attempt_res: std::result::Result<String, ApiCallError> = async {
            let resp = send_once(use_schema, use_effort, use_stream, active_bearer.as_deref())
                .send()
                .await
                .map_err(|e| ApiCallError::retryable_transport(e.into(), false))?;

            let status = resp.status();
            let status_u16 = status.as_u16();
            if !status.is_success() {
                let header_retry_after = extract_retry_after_header(resp.headers());
                let should_retry = extract_should_retry_header(resp.headers());
                let text = resp.text().await.unwrap_or_default();
                let retry_after_secs = header_retry_after
                    .or_else(|| xai_grok_sampler::extract_retry_after_from_body(&text));
                return Err(ApiCallError::Http {
                    status: status_u16,
                    body: text,
                    retry_after_secs,
                    should_retry,
                });
            }

            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if use_stream && content_type.contains("text/event-stream") {
                let stream_start_ms = Utc::now().timestamp_millis();
                let mut byte_stream = resp.bytes_stream();
                let mut buf: Vec<u8> = Vec::new();
                let mut streamed_text = String::new();
                let mut streamed_reasoning = String::new();
                let mut fallback_items: Vec<Value> = Vec::new();
                let mut completed_response: Option<Value> = None;
                let mut noop = |_ev: FreehandEvent| {};
                while let Some(chunk) = byte_stream.next().await {
                    let bytes = chunk.map_err(|e| {
                        ApiCallError::retryable_transport(
                            anyhow::anyhow!("classifier SSE read failed: {e}"),
                            !streamed_text.is_empty(),
                        )
                    })?;
                    buf.extend_from_slice(&bytes);
                    while let Some(idx) = buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = buf.drain(..=idx).collect();
                        process_sse_line(
                            &line_bytes,
                            stream_start_ms,
                            &mut streamed_text,
                            &mut streamed_reasoning,
                            &mut fallback_items,
                            &mut completed_response,
                            &mut noop,
                        )?;
                    }
                }
                if !buf.is_empty() {
                    process_sse_line(
                        &buf,
                        stream_start_ms,
                        &mut streamed_text,
                        &mut streamed_reasoning,
                        &mut fallback_items,
                        &mut completed_response,
                        &mut noop,
                    )?;
                }
                if let Some(final_obj) = completed_response {
                    let parsed = parse_responses_object(&final_obj);
                    if !parsed.assistant_text.is_empty() {
                        return Ok(parsed.assistant_text);
                    }
                }
                if streamed_text.trim().is_empty() {
                    return Err(ApiCallError::Stream {
                        message: "empty SSE stream from classifier Responses API".to_string(),
                        partial_output: false,
                    });
                }
                return Ok(streamed_text);
            }

            let text = resp
                .text()
                .await
                .map_err(|e| ApiCallError::retryable_transport(e.into(), false))?;
            let val: Value = serde_json::from_str(&text)
                .with_context(|| "classifier returned invalid JSON from Responses API")
                .map_err(ApiCallError::non_retryable_transport)?;
            Ok(parse_responses_object(&val).assistant_text)
        }
        .await;

        match attempt_res {
            Ok(text) => {
                // Only commit fallback hints after a 2xx response so a transient 400 error never
                // poisons streaming/json_schema support for the rest of the session.
                hints.json_schema_supported = use_schema;
                if reasoning_effort.is_some() {
                    hints.reasoning_effort_supported = use_effort;
                }
                hints.streaming_supported = use_stream;
                return Ok(text);
            }
            Err(err)
                if err.is_unauthorized() && endpoint.auth_provider.is_some() && !refreshed_auth =>
            {
                refreshed_auth = true;
                let rejected = active_bearer.as_deref().unwrap_or("");
                if let Some(fresh) = endpoint.recover_rejected_bearer(rejected).await {
                    active_bearer = Some(fresh);
                    continue;
                }
                return Err(err.into_anyhow());
            }
            Err(err @ ApiCallError::Http {
                status: 400 | 422, ..
            }) if use_schema && !err.is_context_overflow() => {
                // Backend may reject `text.format` json_schema; retry without it.
                use_schema = false;
                continue;
            }
            Err(err @ ApiCallError::Http {
                status: 400 | 422, ..
            }) if use_effort && !err.is_context_overflow() => {
                // Non-reasoning model may reject `reasoning.effort`; retry without it.
                use_effort = false;
                continue;
            }
            Err(err @ ApiCallError::Http {
                status: 400 | 422, ..
            }) if use_stream && !err.is_context_overflow() => {
                // Backend may reject SSE streaming; fall back to non-streaming.
                use_stream = false;
                continue;
            }
            Err(err) => {
                let Some((is_rate_limited, is_transport_err, retry_after_secs, _summary)) =
                    err.retry_class()
                else {
                    return Err(err.into_anyhow());
                };
                let delay = if is_rate_limited {
                    let next = rate_limit_retries + 1;
                    if next >= rate_limit_threshold {
                        return Err(err.into_anyhow());
                    }
                    rate_limit_retries = next;
                    retry_after_secs
                        .map(Duration::from_secs)
                        .unwrap_or_else(|| xai_grok_sampler::retry_backoff_with_jitter(next))
                } else {
                    let next = transient_retries + 1;
                    if next >= max_retries {
                        return Err(err.into_anyhow());
                    }
                    transient_retries = next;
                    if next == 1 && is_transport_err {
                        xai_grok_sampler::jitter_backoff(
                            xai_grok_sampler::TRANSPORT_REBUILD_BACKOFF,
                        )
                    } else {
                        xai_grok_sampler::retry_after_or_backoff(next, retry_after_secs)
                    }
                };
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Non-streaming, tool-free OpenAI Responses API side-query (used by `/recap` in default Prong mode).
pub(crate) async fn call_responses_text_side_query(
    http: &reqwest::Client,
    endpoint: &FreehandEndpointConfig,
    instructions: &str,
    user_text: &str,
) -> Result<String> {
    let url = format!("{}/responses", endpoint.base_url.trim_end_matches('/'));
    let bearer = endpoint.resolve_bearer_async().await?;
    let body = json!({
        "model": endpoint.model,
        "instructions": instructions,
        "input": [user_text_item(user_text)],
        "stream": false,
        "store": false,
    });
    let build_req = |token: Option<&str>| {
        let mut req = http.post(&url).json(&body);
        if let Some(tok) = token {
            req = req.bearer_auth(tok);
        }
        for (k, v) in &endpoint.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req
    };
    let mut resp = build_req(bearer.as_deref()).send().await?;
    if resp.status().as_u16() == 401 && endpoint.auth_provider.is_some() {
        let rejected = bearer.as_deref().unwrap_or("");
        if let Some(fresh) = endpoint.recover_rejected_bearer(rejected).await {
            resp = build_req(Some(fresh.as_str())).send().await?;
        }
    }
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("side-query Responses API HTTP {}: {}", status.as_u16(), text);
    }
    let val: Value = serde_json::from_str(&text)
        .with_context(|| "side-query returned invalid JSON from Responses API")?;
    Ok(parse_responses_object(&val).assistant_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::freehand::store::create_session_in;
    use tempfile::TempDir;

    fn dummy_endpoint() -> FreehandEndpointConfig {
        FreehandEndpointConfig {
            provider: "openai-responses".to_string(),
            model: "test-model".to_string(),
            base_url: "http://127.0.0.1:1/v1".to_string(),
            workdir: None,
            auth: "api_key".to_string(),
            api_key: None,
            api_key_env: None,
            auth_provider: None,
            reasoning_effort: None,
            context_window: Some(128_000),
            bash_timeout_s: 30,
            extra_headers: vec![],
            max_retries: None,
            rate_limit_retry_threshold: None,
            extra: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn mid_turn_transcript_edit_preserves_tail_and_flags_pending() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(&cwd).unwrap();

        let dir = create_session_in(&root, &cwd, &dummy_endpoint(), true, Some("20261218-040000-abcdef")).unwrap();
        let mut agent = FreehandAgent::open(dir.clone(), dummy_endpoint()).unwrap();
        agent.items = vec![
            user_text_item("old item 1"),
            user_text_item("old item 2"),
        ];
        agent.save_transcript(true).unwrap();

        // Append mid-turn tool output (after saved_len=2)
        agent.items.push(json!({
            "type": "function_call_output",
            "call_id": "c1",
            "output": "ok"
        }));

        // Model edits transcript.json on disk to shrink 2 old items -> 1 item
        atomic_write_json(
            &dir.join("transcript.json"),
            &json!({ "items": [user_text_item("condensed item")] }),
        )
        .unwrap();

        let mut notes = Vec::new();
        agent.load_transcript_if_edited("mid-turn", &mut |ev| {
            if let FreehandEvent::HarnessNote(n) = ev {
                notes.push(n);
            }
        });

        assert!(agent.edited_pending);
        assert_eq!(agent.meta.transcript_edits, 1);
        assert_eq!(agent.items.len(), 2); // 1 edited + 1 preserved tail
        assert_eq!(
            agent.items.get(1).and_then(|v| v.get("call_id")).and_then(Value::as_str),
            Some("c1")
        );
        assert!(notes.first().unwrap().contains("2 -> 1 items"));
        // last_good must still hold the pre-edit 2 items because edited_pending == true
        let good = parse_transcript_items(&fs::read_to_string(agent.last_good_path()).unwrap()).unwrap();
        assert_eq!(good.len(), 2);
    }

    #[test]
    fn corrupt_transcript_edit_keeps_previous_items() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("sessions");
        let cwd = tmp.path().join("proj");
        fs::create_dir_all(&cwd).unwrap();

        let dir = create_session_in(&root, &cwd, &dummy_endpoint(), true, Some("20261218-040001-123456")).unwrap();
        let mut agent = FreehandAgent::open(dir.clone(), dummy_endpoint()).unwrap();
        agent.items = vec![user_text_item("valid item")];
        agent.save_transcript(true).unwrap();

        fs::write(dir.join("transcript.json"), "{ not valid json").unwrap();
        let mut notes = Vec::new();
        agent.load_transcript_if_edited("between turns", &mut |ev| {
            if let FreehandEvent::HarnessNote(n) = ev {
                notes.push(n);
            }
        });

        assert_eq!(agent.items.len(), 1);
        assert!(!agent.edited_pending);
        assert!(notes.first().unwrap().contains("could not be loaded"));
    }
}
