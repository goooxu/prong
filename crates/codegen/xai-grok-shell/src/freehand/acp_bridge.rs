//! ACP bridge connecting FreeHand session management directly into Prong's
//! `MvpAgent` so Minimal TUI (`xai-grok-pager`), headless (`prong -p`), and
//! `prong agent stdio` ALL share the exact same UI, config, and CLI pipeline.
//!
//! Only the session layer is separated:
//! - Storage: `$FREEHAND_HOME/sessions/<YYYYMMDD-HHMMSS-6hex>/` (upstream FreeHand compatible)
//! - Runtime: `FreehandAgent` (minimal prompt, single `bash` tool, model-editable `transcript.json`
//!   with SHA-256 detection + `transcript.last_good.json` rollback, per-turn meter, no auto-compact,
//!   external `git` `snapshots.git` rewind, `session.lock`)

use crate::agent::MvpAgent;
use crate::extensions::notification::{PromptUsage, PromptUsageModel};
use crate::extensions::usage::SessionUsageResponse;
use crate::freehand::prong_tools::{BackgroundWakeEvent, ProngToolkit, ProngToolkitOptions};
use crate::freehand::runtime::{FreehandAgent, FreehandEvent};
use crate::freehand::store::{
    SessionSummary, atomic_write_json, clear_title, create_session_for_mode,
    delete_session_for_mode, extract_item_text, find_session_for_mode,
    fork_session_with_options_in, generate_session_id, list_sessions_for_mode, read_messages,
    read_transcript_items, set_title, validate_session_id,
};
use crate::freehand::{
    FreehandEndpointConfig, SessionMode, flat_sessions_root_for,
    resolve_endpoint_config_with_catalog,
};
use crate::session::fork::{ForkSessionRequest, ForkSessionResponse};
use crate::session::{
    CompactConversationRequest, CompactConversationResponse, ContextInfo, ExtMethodResult,
    RewindMode, RewindPointInfo, RewindPointsResponse, RewindResponse, SessionInfoData,
    SessionInfoResponse,
};
use agent_client_protocol::{self as acp, Client as _};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

/// Deferred FreeHand session metadata held in memory until the first real user prompt
/// (or explicit rename) so opening the TUI or `/resume` picker never pollutes
/// `~/.freehand/sessions/` with meaningless 0-turn session directories.
#[derive(Clone)]
struct PendingFreehandSession {
    session_id: String,
    mode: SessionMode,
    cwd: PathBuf,
    endpoint: crate::freehand::FreehandEndpointConfig,
    interactive: bool,
    yolo_mode: bool,
    permission_mode_hint: Option<String>,
}

/// Broadcast `x.ai/queue/changed` for flat-session modes (`prong` / `--freehand`) so the TUI
/// promotes or retires optimistic `shared_queue` / `running_wake_turn` entries cleanly when
/// prompts or background wakes start and finish (matching `--grok`).
async fn broadcast_freehand_queue_changed(
    gw: &impl acp::Client,
    sid: &acp::SessionId,
    running_prompt_id: Option<String>,
    running_text: Option<String>,
    running_kind: Option<String>,
) {
    let payload = crate::session::prompt_queue::QueueChanged {
        session_id: sid.0.to_string(),
        entries: Vec::new(),
        running_prompt_id,
        running_text,
        running_kind,
        running_combined_texts: None,
    };
    if let Ok(raw) = serde_json::value::to_raw_value(&payload) {
        let ext = acp::ExtNotification::new(
            crate::session::prompt_queue::QUEUE_CHANGED_METHOD,
            raw.into(),
        );
        let _ = gw.ext_notification(ext).await;
    }
}

async fn send_harness_note_ext(
    gw: &impl acp::Client,
    session_id: &acp::SessionId,
    text: String,
    is_replay: bool,
) {
    let notif = crate::extensions::notification::SessionNotification {
        session_id: session_id.clone(),
        update: crate::extensions::notification::SessionUpdate::HarnessNote { text },
        meta: Some(json!({ "isReplay": is_replay })),
    };
    if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
        let ext = acp::ExtNotification::new("x.ai/session/update", raw.into());
        let _ = gw.ext_notification(ext).await;
    }
}

/// Lock-free metadata snapshot mirrored alongside each live `FreehandAgent` so read-only RPCs
/// (`/session-info`, `/context`, `x.ai/session/usage`, `/recap`) return immediately even while a
/// long multi-round turn holds the session's `AsyncMutex`.
#[derive(Clone)]
struct LiveSessionMeta {
    session_id: String,
    session_dir: PathBuf,
    cwd: PathBuf,
    endpoint: FreehandEndpointConfig,
}

/// Per-session turn coordination shared between `handle_prompt`, `spawn_wake_loop`, and
/// `cancel_session` (`Ctrl+C`):
/// - Keeps user and background-wake cancel tokens in separate slots (never overwriting each other).
/// - Gives real user prompts strict priority over background wakes (`pending_user_prompts` cancels
///   any running wake and prevents a waiting wake from stealing `handle.lock()`).
/// - Tracks `cancel_epoch` + `last_cancel_at` so stale `<monitor-event>` / completion wakes queued
///   before a user `Ctrl+C` are discarded instead of hijacking the session right after cancellation.
#[derive(Default)]
pub struct SessionTurnControl {
    user_cancel: Option<CancellationToken>,
    wake_cancel: Option<CancellationToken>,
    pending_user_prompts: usize,
    user_idle: Rc<tokio::sync::Notify>,
    cancel_epoch: u64,
    last_cancel_at: Option<std::time::Instant>,
}

impl SessionTurnControl {
    /// Cancel every active turn (user and/or background wake) and bump the cancel epoch so
    /// wakes enqueued before this cancellation are discarded.
    pub fn cancel_now(&mut self, now: std::time::Instant) {
        self.cancel_epoch = self.cancel_epoch.saturating_add(1);
        self.last_cancel_at = Some(now);
        if let Some(ref tok) = self.user_cancel {
            tok.cancel();
        }
        if let Some(ref tok) = self.wake_cancel {
            tok.cancel();
        }
        // Wake any waiter parked on `user_idle` so it re-checks `should_drop_wake` immediately.
        self.user_idle.notify_waiters();
    }

    pub fn cancel_epoch(&self) -> u64 {
        self.cancel_epoch
    }

    /// Record that a real user prompt is waiting for (or running on) the session lock, and
    /// immediately cancel any active background wake so the user never waits behind a monitor wake.
    pub fn begin_user_prompt(&mut self) {
        self.pending_user_prompts = self.pending_user_prompts.saturating_add(1);
        if let Some(ref tok) = self.wake_cancel {
            tok.cancel();
        }
    }

    pub fn end_user_prompt(&mut self) {
        self.pending_user_prompts = self.pending_user_prompts.saturating_sub(1);
        if self.pending_user_prompts == 0 {
            self.user_idle.notify_waiters();
        }
    }

    pub fn user_idle_notifier(&self) -> Rc<tokio::sync::Notify> {
        self.user_idle.clone()
    }

    pub fn has_pending_user_prompt(&self) -> bool {
        self.pending_user_prompts > 0
    }

    pub fn set_user_cancel(&mut self, tok: Option<CancellationToken>) {
        self.user_cancel = tok;
    }

    pub fn set_wake_cancel(&mut self, tok: Option<CancellationToken>) {
        self.wake_cancel = tok;
    }

    /// Whether a background wake received at `wake_epoch` with timestamp `enqueued_at` has been
    /// invalidated by a user `Ctrl+C` cancellation and should be dropped.
    pub fn should_drop_wake(
        &self,
        wake_epoch: u64,
        enqueued_at: std::time::Instant,
    ) -> bool {
        if self.cancel_epoch != wake_epoch {
            return true;
        }
        self.last_cancel_at.is_some_and(|t| enqueued_at <= t)
    }
}

struct UserPromptSlotGuard {
    ctrl: Rc<RefCell<SessionTurnControl>>,
}

impl UserPromptSlotGuard {
    fn acquire(ctrl: Rc<RefCell<SessionTurnControl>>) -> Self {
        ctrl.borrow_mut().begin_user_prompt();
        Self { ctrl }
    }
}

impl Drop for UserPromptSlotGuard {
    fn drop(&mut self) {
        let mut c = self.ctrl.borrow_mut();
        c.set_user_cancel(None);
        c.end_user_prompt();
    }
}

/// Resident flat sessions owned by `MvpAgent` for `Prong` default and `--freehand` modes.
#[derive(Default)]
pub(crate) struct FreehandSessionHost {
    sessions: RefCell<HashMap<String, Rc<AsyncMutex<FreehandAgent>>>>,
    live_meta: RefCell<HashMap<String, Rc<RefCell<LiveSessionMeta>>>>,
    pending: RefCell<HashMap<String, PendingFreehandSession>>,
    turn_controls: RefCell<HashMap<String, Rc<RefCell<SessionTurnControl>>>>,
    session_lifetimes: RefCell<HashMap<String, CancellationToken>>,
}

impl FreehandSessionHost {
    fn get_session(&self, sid: &acp::SessionId) -> Option<Rc<AsyncMutex<FreehandAgent>>> {
        self.sessions.borrow().get(sid.0.as_ref()).cloned()
    }

    fn get_live_meta(&self, sid: &acp::SessionId) -> Option<LiveSessionMeta> {
        self.live_meta
            .borrow()
            .get(sid.0.as_ref())
            .map(|m| m.borrow().clone())
    }

    fn update_live_endpoint(&self, sid: &acp::SessionId, endpoint: FreehandEndpointConfig) {
        if let Some(m) = self.live_meta.borrow().get(sid.0.as_ref()) {
            m.borrow_mut().endpoint = endpoint;
        }
    }

    fn turn_control_for(&self, sid: &str) -> Rc<RefCell<SessionTurnControl>> {
        self.turn_controls
            .borrow_mut()
            .entry(sid.to_string())
            .or_default()
            .clone()
    }

    fn get_pending(&self, sid: &acp::SessionId) -> Option<PendingFreehandSession> {
        self.pending.borrow().get(sid.0.as_ref()).cloned()
    }

    fn insert_pending(&self, pending: PendingFreehandSession) {
        self.pending
            .borrow_mut()
            .insert(pending.session_id.clone(), pending);
    }

    fn update_pending<F>(&self, sid: &acp::SessionId, f: F) -> Option<PendingFreehandSession>
    where
        F: FnOnce(&mut PendingFreehandSession),
    {
        let mut map = self.pending.borrow_mut();
        let entry = map.get_mut(sid.0.as_ref())?;
        f(entry);
        Some(entry.clone())
    }

    async fn ensure_materialized(
        &self,
        agent: &MvpAgent,
        sid: &acp::SessionId,
    ) -> Result<Option<Rc<AsyncMutex<FreehandAgent>>>, acp::Error> {
        if let Some(existing) = self.get_session(sid) {
            return Ok(Some(existing));
        }
        let Some(pending) = self.pending.borrow_mut().remove(sid.0.as_ref()) else {
            return Ok(None);
        };
        let session_dir = create_session_for_mode(
            pending.mode,
            &pending.cwd,
            &pending.endpoint,
            pending.interactive,
            Some(&pending.session_id),
        )
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        let mut fh_agent =
            FreehandAgent::open_with_mode(session_dir.clone(), pending.endpoint.clone(), pending.mode)
                .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        let mut wake_rx_opt = None;
        if pending.mode == SessionMode::Prong {
            let cli_rules = agent.cfg.borrow().cli_agent_overrides.permission_rules.clone();
            let wake_tx = if pending.interactive {
                let (tx, rx) = mpsc::unbounded_channel::<BackgroundWakeEvent>();
                wake_rx_opt = Some(rx);
                Some(tx)
            } else {
                None
            };
            let toolkit = ProngToolkit::new(ProngToolkitOptions {
                session_id: acp::SessionId::new(pending.session_id.clone()),
                cwd: pending.cwd.clone(),
                session_dir,
                endpoint: pending.endpoint,
                gateway: Some(agent.gateway.clone()),
                interactive: pending.interactive,
                yolo_mode: pending.yolo_mode,
                permission_mode_hint: pending.permission_mode_hint,
                cli_permission_rules: cli_rules,
                inherited_permissions: None,
                subagent_depth: 0,
                wake_tx,
            })
            .await
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
            fh_agent.attach_prong_toolkit(toolkit);
        }
        let sid_str = pending.session_id.clone();
        let rc = self.insert_session(pending.session_id, fh_agent);
        if let Some(wake_rx) = wake_rx_opt {
            self.spawn_wake_loop(agent, &sid_str, rc.clone(), wake_rx);
        }
        Ok(Some(rc))
    }

    fn insert_session(&self, sid: String, agent: FreehandAgent) -> Rc<AsyncMutex<FreehandAgent>> {
        self.pending.borrow_mut().remove(&sid);
        let meta = Rc::new(RefCell::new(LiveSessionMeta {
            session_id: agent.session_id.clone(),
            session_dir: agent.session_dir.clone(),
            cwd: agent.cwd.clone(),
            endpoint: agent.endpoint.clone(),
        }));
        let rc = Rc::new(AsyncMutex::new(agent));
        self.sessions.borrow_mut().insert(sid.clone(), rc.clone());
        self.live_meta.borrow_mut().insert(sid.clone(), meta);
        let _ = self.turn_control_for(&sid);
        rc
    }

    fn insert_alias(
        &self,
        alias: String,
        canonical_id: &str,
        handle: Rc<AsyncMutex<FreehandAgent>>,
    ) {
        self.pending.borrow_mut().remove(&alias);
        if let Some(meta) = self.live_meta.borrow().get(canonical_id).cloned() {
            self.live_meta.borrow_mut().insert(alias.clone(), meta);
        }
        let ctrl = self.turn_control_for(canonical_id);
        self.turn_controls.borrow_mut().insert(alias.clone(), ctrl);
        self.sessions.borrow_mut().insert(alias, handle);
    }

    fn spawn_wake_loop(
        &self,
        agent: &MvpAgent,
        sid_str: &str,
        handle: Rc<AsyncMutex<FreehandAgent>>,
        mut wake_rx: mpsc::UnboundedReceiver<BackgroundWakeEvent>,
    ) {
        let lifetime = CancellationToken::new();
        if let Some(old) = self
            .session_lifetimes
            .borrow_mut()
            .insert(sid_str.to_string(), lifetime.clone())
        {
            old.cancel();
        }
        let gw = agent.gateway.clone();
        let sid = acp::SessionId::new(sid_str.to_string());
        let sid_key = sid_str.to_string();
        let turn_ctrl = self.turn_control_for(sid_str);
        let max_rounds = agent
            .cfg
            .borrow()
            .cli_agent_overrides
            .max_turns
            .map(|n| n as usize);

        tokio::task::spawn_local(async move {
            while let Some(wake) = tokio::select! {
                biased;
                () = lifetime.cancelled() => None,
                ev = wake_rx.recv() => ev,
            } {
                if lifetime.is_cancelled() {
                    break;
                }
                if wake
                    .delivered
                    .as_ref()
                    .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                {
                    tracing::debug!(
                        session_id = %sid_key,
                        prompt_id = %wake.prompt_id,
                        "dropping background wake: monitor event already injected mid-turn"
                    );
                    continue;
                }
                let wake_epoch = turn_ctrl.borrow().cancel_epoch();
                let idle_notify = turn_ctrl.borrow().user_idle_notifier();
                // Real user prompts always take priority over background wakes: instead of
                // dropping a completion wake that arrives mid-turn, park until user turns finish
                // (still dropping immediately if the user hits Ctrl+C or if a monitor event was
                // already injected mid-turn between tool rounds).
                let fh_guard_opt = loop {
                    if lifetime.is_cancelled() {
                        break None;
                    }
                    if wake
                        .delivered
                        .as_ref()
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                    {
                        break None;
                    }
                    if turn_ctrl
                        .borrow()
                        .should_drop_wake(wake_epoch, wake.enqueued_at)
                    {
                        if let Some(ref flag) = wake.delivered {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                        tracing::debug!(
                            session_id = %sid_key,
                            prompt_id = %wake.prompt_id,
                            "dropping stale background wake enqueued before user cancel"
                        );
                        break None;
                    }
                    if turn_ctrl.borrow().has_pending_user_prompt() {
                        let notified = idle_notify.notified();
                        if turn_ctrl.borrow().has_pending_user_prompt() {
                            tokio::select! {
                                biased;
                                () = lifetime.cancelled() => break None,
                                () = notified => continue,
                            }
                        }
                    }

                    let guard = tokio::select! {
                        biased;
                        () = lifetime.cancelled() => break None,
                        g = handle.lock() => g,
                    };
                    if lifetime.is_cancelled() {
                        break None;
                    }
                    if wake
                        .delivered
                        .as_ref()
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                    {
                        break None;
                    }
                    if turn_ctrl
                        .borrow()
                        .should_drop_wake(wake_epoch, wake.enqueued_at)
                    {
                        if let Some(ref flag) = wake.delivered {
                            flag.store(true, std::sync::atomic::Ordering::Release);
                        }
                        tracing::debug!(
                            session_id = %sid_key,
                            prompt_id = %wake.prompt_id,
                            "dropping background wake after lock acquire: cancelled by user"
                        );
                        break None;
                    }
                    if turn_ctrl.borrow().has_pending_user_prompt() {
                        // A user prompt arrived while we awaited the lock: release immediately
                        // and wait for the user turn to finish instead of dropping this wake.
                        drop(guard);
                        tokio::task::yield_now().await;
                        continue;
                    }
                    break Some(guard);
                };
                let Some(mut fh_guard) = fh_guard_opt else {
                    if lifetime.is_cancelled() {
                        break;
                    }
                    continue;
                };
                if wake
                    .delivered
                    .as_ref()
                    .is_some_and(|flag| flag.swap(true, std::sync::atomic::Ordering::AcqRel))
                {
                    tracing::debug!(
                        session_id = %sid_key,
                        prompt_id = %wake.prompt_id,
                        "dropping background wake: claimed mid-turn before wake turn started"
                    );
                    continue;
                }
                // Drop stale background wakes whose task was already consumed during the active
                // turn (e.g. via `get_task_output`, `wait_tasks`, or `kill_task`), matching `--grok`.
                if let Some(ref tid) = wake.task_id {
                    if fh_guard.is_task_completion_reported(tid).await {
                        tracing::debug!(
                            session_id = %sid_key,
                            task_id = %tid,
                            "dropping stale background wake: completion already reported/consumed"
                        );
                        continue;
                    }
                    fh_guard.mark_task_completion_reported(tid).await;
                }
                let turn_start = std::time::Instant::now();
                let turn_cancel = lifetime.child_token();
                turn_ctrl
                    .borrow_mut()
                    .set_wake_cancel(Some(turn_cancel.clone()));
                broadcast_freehand_queue_changed(
                    &gw,
                    &sid,
                    Some(wake.prompt_id.clone()),
                    None,
                    Some("prompt".to_string()),
                )
                .await;

                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<FreehandEvent>();
                let gw_pump = gw.clone();
                let sid_pump = sid.clone();
                let pid_pump = wake.prompt_id.clone();

                let pump_task = tokio::task::spawn_local(async move {
                    while let Some(ev) = ev_rx.recv().await {
                        match ev {
                            FreehandEvent::TextDelta(delta) => {
                                let update = acp::SessionUpdate::AgentMessageChunk(
                                    acp::ContentChunk::new(acp::ContentBlock::Text(
                                        acp::TextContent::new(delta),
                                    )),
                                );
                                let meta = json!({ "promptId": pid_pump });
                                let notif = acp::SessionNotification::new(sid_pump.clone(), update)
                                    .meta(meta.as_object().cloned());
                                let _ = gw_pump.session_notification(notif).await;
                            }
                            FreehandEvent::ReasoningDelta {
                                delta,
                                stream_start_ms,
                            } => {
                                let update = acp::SessionUpdate::AgentThoughtChunk(
                                    acp::ContentChunk::new(acp::ContentBlock::Text(
                                        acp::TextContent::new(delta),
                                    )),
                                );
                                let meta = json!({
                                    "promptId": pid_pump,
                                    "streamStartMs": stream_start_ms,
                                    "agentTimestampMs": chrono::Utc::now().timestamp_millis(),
                                });
                                let notif = acp::SessionNotification::new(sid_pump.clone(), update)
                                    .meta(meta.as_object().cloned());
                                let _ = gw_pump.session_notification(notif).await;
                            }
                            FreehandEvent::TextComplete(_)
                            | FreehandEvent::ToolCall { .. }
                            | FreehandEvent::ToolResult { .. } => {}
                            FreehandEvent::HarnessNote(note) | FreehandEvent::Meter(note) => {
                                send_harness_note_ext(&gw_pump, &sid_pump, note, false).await;
                            }
                        }
                    }
                });

                let turn_res = fh_guard
                    .run_synthetic_turn(&wake.message, max_rounds, turn_cancel.clone(), |ev| {
                        let _ = ev_tx.send(ev);
                    })
                    .await;
                drop(ev_tx);
                let _ = pump_task.await;
                turn_ctrl.borrow_mut().set_wake_cancel(None);

                let elapsed_ms = turn_start.elapsed().as_millis() as u64;
                let (stop_reason, agent_result, usage) = match turn_res {
                    Ok(outcome) => {
                        let u = Some(build_prompt_usage(&fh_guard));
                        let reason = if turn_cancel.is_cancelled() {
                            "cancelled"
                        } else if outcome.hit_max_rounds {
                            "max_turn_requests"
                        } else {
                            "end_turn"
                        };
                        (reason.to_string(), Some(outcome.reply), u)
                    }
                    Err(err) => ("error".to_string(), Some(err.to_string()), None),
                };
                drop(fh_guard);

                let notif = crate::extensions::notification::SessionNotification {
                    session_id: sid.clone(),
                    update: crate::extensions::notification::SessionUpdate::TurnCompleted {
                        prompt_id: wake.prompt_id,
                        stop_reason,
                        agent_result,
                        error_kind: None,
                        usage,
                        elapsed_ms: Some(elapsed_ms),
                    },
                    meta: Some(json!({ "isReplay": false })),
                };
                if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
                    let ext = acp::ExtNotification::new("x.ai/session/update", raw.into());
                    let _ = gw.ext_notification(ext).await;
                }
                broadcast_freehand_queue_changed(&gw, &sid, None, None, None).await;
            }
        });
    }

    pub(crate) fn remove_session(&self, sid: &acp::SessionId) -> bool {
        if let Some(life) = self.session_lifetimes.borrow_mut().remove(sid.0.as_ref()) {
            life.cancel();
        }
        if let Some(ctrl) = self.turn_controls.borrow_mut().remove(sid.0.as_ref()) {
            ctrl.borrow_mut().cancel_now(std::time::Instant::now());
        }
        let removed_live = self.sessions.borrow_mut().remove(sid.0.as_ref()).is_some();
        self.live_meta.borrow_mut().remove(sid.0.as_ref());
        let removed_pending = self.pending.borrow_mut().remove(sid.0.as_ref()).is_some();
        removed_live || removed_pending
    }

    pub(crate) fn cancel_session(&self, sid: &acp::SessionId) {
        if let Some(ctrl) = self.turn_controls.borrow().get(sid.0.as_ref()).cloned() {
            ctrl.borrow_mut().cancel_now(std::time::Instant::now());
        }
    }

    pub(crate) fn cancel_all(&self) {
        for life in self.session_lifetimes.borrow().values() {
            life.cancel();
        }
        let now = std::time::Instant::now();
        for ctrl in self.turn_controls.borrow().values() {
            ctrl.borrow_mut().cancel_now(now);
        }
    }

    fn first_session_id(&self) -> Option<String> {
        self.sessions
            .borrow()
            .keys()
            .next()
            .cloned()
            .or_else(|| self.pending.borrow().keys().next().cloned())
    }
}

fn extract_meta_str<'a>(meta: Option<&'a acp::Meta>, key: &str) -> Option<&'a str> {
    meta.and_then(|m| m.get(key)).and_then(Value::as_str)
}

fn resolve_agent_endpoint(
    agent: &MvpAgent,
    model_override: Option<&str>,
    effort_override: Option<&str>,
) -> crate::freehand::FreehandEndpointConfig {
    let cfg = agent.cfg.borrow();
    let catalog = agent.models_manager.models();
    let eff_str = effort_override
        .map(str::to_owned)
        .or_else(|| cfg.reasoning_effort_override.map(|e| e.to_string()));
    resolve_endpoint_config_with_catalog(&cfg, &catalog, model_override, eff_str.as_deref())
}

fn default_freehand_effort_options() -> Vec<xai_grok_sampling_types::ReasoningEffortOption> {
    use xai_grok_sampling_types::{ReasoningEffort, ReasoningEffortOption};
    [
        (ReasoningEffort::Low, "Low"),
        (ReasoningEffort::Medium, "Medium"),
        (ReasoningEffort::High, "High"),
        (ReasoningEffort::Xhigh, "Extra High"),
        (ReasoningEffort::Max, "Max"),
    ]
    .into_iter()
    .map(|(value, label)| ReasoningEffortOption {
        id: value.as_ref().to_string(),
        value,
        label: label.to_string(),
        description: None,
        default: false,
    })
    .collect()
}

fn catalog_entry_for_model<'a>(
    catalog: &'a indexmap::IndexMap<String, crate::agent::config::ModelEntry>,
    model_id: &str,
) -> Option<&'a crate::agent::config::ModelEntry> {
    catalog
        .get(model_id)
        .or_else(|| catalog.values().find(|e| e.info.model == model_id))
}

fn catalog_supports_context_window(
    agent: &MvpAgent,
    model_id: &str,
    window: std::num::NonZeroU64,
) -> bool {
    let catalog = agent.models_manager.models();
    catalog_entry_for_model(&catalog, model_id)
        .is_some_and(|e| e.info.supports_context_window(window))
}

/// Parse & validate `_meta.contextWindow` on `set_session_model` in `prong` / `--freehand` modes.
/// Mirrors `--grok`'s `resolve_switch_window`: rejects malformed or unsupported values.
fn resolve_freehand_switch_window(
    agent: &MvpAgent,
    model_id: &str,
    meta: Option<&acp::Meta>,
) -> Result<Option<u64>, acp::Error> {
    let Some(raw) = meta.and_then(|m| m.get(xai_grok_sampling_types::CONTEXT_WINDOW_META_KEY)) else {
        return Ok(None);
    };
    let catalog = agent.models_manager.models();
    let window = raw
        .as_u64()
        .and_then(std::num::NonZeroU64::new)
        .filter(|w| {
            catalog_entry_for_model(&catalog, model_id)
                .is_some_and(|e| e.info.supports_context_window(*w))
        })
        .ok_or_else(|| {
            acp::Error::invalid_params().data(format!(
                "model '{model_id}' does not support context window {raw}"
            ))
        })?;
    Ok(Some(window.get()))
}

fn build_session_model_state(
    agent: &MvpAgent,
    active_model: &str,
    active_effort: Option<&str>,
    active_context_window: Option<u64>,
) -> (acp::SessionModelState, Vec<acp::SessionConfigOption>) {
    let mut models = agent.model_state(None);
    let catalog = agent.models_manager.models();

    // Map `active_model` (which may be a wire slug like `deepseek-ai/...` rather than the
    // `[model.<key>]` catalog alias) back to the matching `available_models` key so the
    // pager's `ModelState` always finds the active model instead of returning `NoActiveModel`.
    if !active_model.is_empty() {
        let matched_catalog_id = models
            .available_models
            .iter()
            .find(|m| m.model_id.0.as_ref() == active_model)
            .map(|m| m.model_id.clone())
            .or_else(|| {
                catalog
                    .iter()
                    .find(|(_, entry)| entry.info.model == active_model)
                    .and_then(|(k, _)| {
                        models
                            .available_models
                            .iter()
                            .find(|m| m.model_id.0.as_ref() == k.as_str())
                            .map(|m| m.model_id.clone())
                    })
            });

        if let Some(id) = matched_catalog_id {
            models.current_model_id = id;
        } else {
            // Ad-hoc model (e.g. from an imported upstream ~/.freehand/ session) not in config.toml:
            // add a synthetic entry so the pager still sees an active model with effort support.
            let id = acp::ModelId::new(active_model.to_string());
            let meta = json!({
                "supportsReasoningEffort": true,
            });
            models.available_models.push(
                acp::ModelInfo::new(id.clone(), active_model.to_string())
                    .meta(meta.as_object().cloned()),
            );
            models.current_model_id = id;
        }
    }

    let parsed_effort = active_effort
        .and_then(xai_grok_sampling_types::parse_canonical_effort_token)
        .or_else(|| {
            catalog
                .get(models.current_model_id.0.as_ref())
                .and_then(|e| e.info.reasoning_effort)
        });

    let catalog_entry = catalog.get(models.current_model_id.0.as_ref());
    let supports_effort = catalog_entry
        .map(|e| e.info.supports_reasoning_effort || !e.info.reasoning_efforts.is_empty())
        .unwrap_or(true);
    let effort_options = catalog_entry
        .filter(|e| !e.info.reasoning_efforts.is_empty())
        .map(|e| e.info.reasoning_efforts.clone())
        .unwrap_or_else(|| {
            if supports_effort {
                default_freehand_effort_options()
            } else {
                Vec::new()
            }
        });

    // Stamp active reasoning effort, capability & context window onto the active model's ACP meta so
    // Minimal TUI's status bar, `/effort`, `/context`, and `/context-window` stay in sync.
    if let Some(active_info) = models
        .available_models
        .iter_mut()
        .find(|m| m.model_id == models.current_model_id)
    {
        let mut meta = active_info.meta.clone().unwrap_or_default();
        meta.insert("supportsReasoningEffort".into(), json!(supports_effort));
        if let Some(eff) = parsed_effort {
            meta.insert("reasoningEffort".into(), json!(eff.as_ref()));
        } else {
            meta.remove("reasoningEffort");
        }
        if let Some(cw) = active_context_window.filter(|&w| w > 0) {
            meta.insert(
                xai_grok_sampling_types::CONTEXT_WINDOW_META_KEY.into(),
                json!(cw),
            );
        }
        active_info.meta = Some(meta);
    }

    let config_options = crate::agent::session_config::build_acp_config_options(
        &models.available_models,
        &models.current_model_id,
        &effort_options,
        parsed_effort,
    );
    (models, config_options)
}

/// Handle `acp::Agent::new_session` in FreeHand mode.
pub(crate) async fn handle_new_session(
    agent: &MvpAgent,
    arguments: acp::NewSessionRequest,
) -> Result<acp::NewSessionResponse, acp::Error> {
    let cwd = if arguments.cwd.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        arguments.cwd.clone()
    };

    let explicit_id = extract_meta_str(arguments.meta.as_ref(), "x.ai/sessionId")
        .or_else(|| extract_meta_str(arguments.meta.as_ref(), "sessionId"));
    let model_override = extract_meta_str(arguments.meta.as_ref(), "modelId")
        .or_else(|| extract_meta_str(arguments.meta.as_ref(), "model"));
    let effort_override = extract_meta_str(arguments.meta.as_ref(), "reasoningEffort");
    let non_interactive = arguments
        .meta
        .as_ref()
        .and_then(|m| m.get("nonInteractive"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mode = agent.active_session_mode();
    let sessions_root = flat_sessions_root_for(mode);
    let yolo_mode = arguments
        .meta
        .as_ref()
        .and_then(|m| m.get("yoloMode").or_else(|| m.get("yolo_mode")))
        .and_then(Value::as_bool)
        .unwrap_or(agent.default_yolo_mode());
    let permission_mode_hint = extract_meta_str(arguments.meta.as_ref(), "permissionMode")
        .or_else(|| extract_meta_str(arguments.meta.as_ref(), "permission_mode"))
        .map(str::to_owned);

    let endpoint = resolve_agent_endpoint(agent, model_override, effort_override);
    let sid_str = match explicit_id {
        Some(id) => {
            validate_session_id(id)
                .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
            let target_dir = sessions_root.join(id);
            let existing_sid = acp::SessionId::new(id.to_owned());
            if target_dir.exists()
                || agent.freehand_host.get_session(&existing_sid).is_some()
                || agent.freehand_host.get_pending(&existing_sid).is_some()
            {
                return Err(acp::Error::invalid_params()
                    .data(format!("session '{id}' already exists")));
            }
            id.to_owned()
        }
        None => generate_session_id(),
    };
    let transcript_path = sessions_root
        .join(&sid_str)
        .join("transcript.json")
        .to_string_lossy()
        .to_string();
    let session_id = acp::SessionId::new(sid_str.clone());
    agent.freehand_host.insert_pending(PendingFreehandSession {
        session_id: sid_str,
        mode,
        cwd,
        endpoint: endpoint.clone(),
        interactive: !non_interactive,
        yolo_mode,
        permission_mode_hint,
    });

    let (models, config_options) = build_session_model_state(
        agent,
        &endpoint.model,
        endpoint.reasoning_effort.as_deref(),
        endpoint.context_window,
    );
    let meta = json!({
        "sessionMode": mode.as_str(),
        "transcriptPath": transcript_path,
    });

    Ok(acp::NewSessionResponse::new(session_id)
        .models(Some(models))
        .config_options(Some(config_options))
        .meta(meta.as_object().cloned()))
}

/// Replay a FreeHand session's persisted `transcript.json` over ACP so Minimal TUI
/// renders the full resumed conversation cleanly.
async fn replay_transcript_to_client(
    agent: &MvpAgent,
    session_id: &acp::SessionId,
    items: &[Value],
) {
    for item in items {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");

        if role == "user" {
            let text = extract_item_text(item);
            if text.is_empty() {
                continue;
            }
            let trimmed = text.trim_start();
            if trimmed.starts_with("[harness]")
                || trimmed.starts_with("<system-reminder>")
                || trimmed.starts_with("<monitor-event")
            {
                send_harness_note_ext(&agent.gateway, session_id, text, true).await;
            } else {
                let clean = text.rsplit("</context>").next().unwrap_or(&text).trim();
                let notif = acp::SessionNotification::new(
                    session_id.clone(),
                    acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(clean.to_string())),
                    )),
                );
                let _ = agent.gateway.session_notification(notif).await;
            }
        } else if role == "assistant" {
            let text = extract_item_text(item);
            if !text.is_empty() {
                let notif = acp::SessionNotification::new(
                    session_id.clone(),
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(text)),
                    )),
                );
                let _ = agent.gateway.session_notification(notif).await;
            }
        } else if kind == "function_call" {
            let call_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("call_0");
            let tool_name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("bash");
            let args_raw = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let parsed_args = serde_json::from_str::<Value>(args_raw).unwrap_or_else(|_| json!({}));
            let summary = parsed_args
                .get("command")
                .or_else(|| parsed_args.get("file_path"))
                .or_else(|| parsed_args.get("path"))
                .or_else(|| parsed_args.get("pattern"))
                .and_then(Value::as_str)
                .unwrap_or(args_raw);
            let title = format!("{tool_name}: {}", summary.chars().take(60).collect::<String>());
            let tc = acp::ToolCall::new(acp::ToolCallId::new(call_id.to_string()), title)
                .kind(acp::ToolKind::Execute)
                .status(acp::ToolCallStatus::Completed)
                .raw_input(parsed_args);
            let notif = acp::SessionNotification::new(
                session_id.clone(),
                acp::SessionUpdate::ToolCall(tc),
            );
            let _ = agent.gateway.session_notification(notif).await;
        } else if kind == "function_call_output" {
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or("call_0");
            let output = item.get("output").and_then(Value::as_str).unwrap_or("");
            let fields = acp::ToolCallUpdateFields::new()
                .status(acp::ToolCallStatus::Completed)
                .content(vec![acp::ToolCallContent::Content(acp::Content::new(
                    acp::ContentBlock::Text(acp::TextContent::new(output.to_string())),
                ))])
                .raw_output(json!({ "output": output }));
            let upd = acp::ToolCallUpdate::new(acp::ToolCallId::new(call_id.to_string()), fields);
            let notif = acp::SessionNotification::new(
                session_id.clone(),
                acp::SessionUpdate::ToolCallUpdate(upd),
            );
            let _ = agent.gateway.session_notification(notif).await;
        }
    }
}

async fn attach_freehand_session(
    agent: &MvpAgent,
    session_id: &acp::SessionId,
    cwd_hint: &std::path::Path,
    meta: Option<&acp::Meta>,
    replay: bool,
) -> Result<(acp::SessionModelState, Vec<acp::SessionConfigOption>), acp::Error> {
    let cwd_opt = if cwd_hint.as_os_str().is_empty() {
        None
    } else {
        Some(cwd_hint)
    };
    let model_override = extract_meta_str(meta, "modelId").or_else(|| extract_meta_str(meta, "model"));
    let effort_override = extract_meta_str(meta, "reasoningEffort");

    let mode = agent.active_session_mode();
    let existing = agent.freehand_host.get_session(session_id);
    let (model_name, effort_opt, cw_opt, replay_items) = if let Some(handle) = existing {
        let guard = handle.lock().await;
        (
            guard.endpoint.model.clone(),
            guard.endpoint.reasoning_effort.clone(),
            guard.endpoint.context_window,
            guard.items.clone(),
        )
    } else {
        let dir = find_session_for_mode(mode, session_id.0.as_ref(), cwd_opt).map_err(|e| {
            acp::Error::resource_not_found(Some(format!("session not found: {e}")))
        })?;
        let mut endpoint = resolve_agent_endpoint(agent, model_override, effort_override);
        // Honor the session's persisted model, effort & context window if caller did not override
        if let Ok(raw_cfg) = std::fs::read_to_string(dir.join("config.json"))
            && let Ok(saved_cfg) =
                serde_json::from_str::<crate::freehand::FreehandEndpointConfig>(&raw_cfg)
        {
            let eff = effort_override.or(saved_cfg.reasoning_effort.as_deref());
            if model_override.is_none() && !saved_cfg.model.is_empty() {
                endpoint = resolve_agent_endpoint(agent, Some(&saved_cfg.model), eff);
                if let Some(saved_cw) = saved_cfg
                    .context_window
                    .and_then(std::num::NonZeroU64::new)
                    && catalog_supports_context_window(agent, &saved_cfg.model, saved_cw)
                {
                    endpoint.context_window = Some(saved_cw.get());
                }
            } else if effort_override.is_none() && saved_cfg.reasoning_effort.is_some() {
                endpoint.reasoning_effort = saved_cfg.reasoning_effort;
            }
        }
        let mut fh_agent = FreehandAgent::open_with_mode(dir.clone(), endpoint.clone(), mode)
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        let canonical_id = fh_agent.session_id.clone();
        let mut wake_rx_opt = None;
        if mode == SessionMode::Prong {
            let is_headless =
                agent.cfg.borrow().mode == crate::agent::config::AgentMode::Headless;
            let yolo_mode = meta
                .and_then(|m| m.get("yoloMode").or_else(|| m.get("yolo_mode")))
                .and_then(Value::as_bool)
                .unwrap_or(agent.default_yolo_mode());
            let permission_mode_hint = extract_meta_str(meta, "permissionMode")
                .or_else(|| extract_meta_str(meta, "permission_mode"))
                .map(str::to_owned);
            let cli_rules = agent.cfg.borrow().cli_agent_overrides.permission_rules.clone();
            let wake_tx = if !is_headless {
                let (tx, rx) = mpsc::unbounded_channel::<BackgroundWakeEvent>();
                wake_rx_opt = Some(rx);
                Some(tx)
            } else {
                None
            };
            let toolkit = ProngToolkit::new(ProngToolkitOptions {
                session_id: acp::SessionId::new(canonical_id.clone()),
                cwd: fh_agent.cwd.clone(),
                session_dir: dir,
                endpoint: endpoint.clone(),
                gateway: Some(agent.gateway.clone()),
                interactive: !is_headless,
                yolo_mode,
                permission_mode_hint,
                cli_permission_rules: cli_rules,
                inherited_permissions: None,
                subagent_depth: 0,
                wake_tx,
            })
            .await
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
            fh_agent.attach_prong_toolkit(toolkit);
        }
        let items = fh_agent.items.clone();
        let handle = agent
            .freehand_host
            .insert_session(canonical_id.clone(), fh_agent);
        if let Some(wake_rx) = wake_rx_opt {
            agent
                .freehand_host
                .spawn_wake_loop(agent, &canonical_id, handle.clone(), wake_rx);
        }
        // If caller resumed by prefix or title, alias the requested session_id to the same handle.
        if session_id.0.as_ref() != canonical_id {
            agent
                .freehand_host
                .insert_alias(session_id.0.to_string(), &canonical_id, handle);
        }
        (
            endpoint.model,
            endpoint.reasoning_effort,
            endpoint.context_window,
            items,
        )
    };

    if replay && !replay_items.is_empty() {
        replay_transcript_to_client(agent, session_id, &replay_items).await;
    }

    Ok(build_session_model_state(
        agent,
        &model_name,
        effort_opt.as_deref(),
        cw_opt,
    ))
}

/// Handle `acp::Agent::load_session` in FreeHand mode.
pub(crate) async fn handle_load_session(
    agent: &MvpAgent,
    arguments: acp::LoadSessionRequest,
) -> Result<acp::LoadSessionResponse, acp::Error> {
    let is_headless =
        agent.cfg.borrow().mode == crate::agent::config::AgentMode::Headless;
    let (models, config_options) = attach_freehand_session(
        agent,
        &arguments.session_id,
        &arguments.cwd,
        arguments.meta.as_ref(),
        !is_headless,
    )
    .await?;
    Ok(acp::LoadSessionResponse::new()
        .models(Some(models))
        .config_options(Some(config_options)))
}

/// Handle `acp::Agent::resume_session` in FreeHand mode.
pub(crate) async fn handle_resume_session(
    agent: &MvpAgent,
    arguments: acp::ResumeSessionRequest,
) -> Result<acp::ResumeSessionResponse, acp::Error> {
    let (models, config_options) = attach_freehand_session(
        agent,
        &arguments.session_id,
        &arguments.cwd,
        arguments.meta.as_ref(),
        false,
    )
    .await?;
    Ok(acp::ResumeSessionResponse::new()
        .models(Some(models))
        .config_options(Some(config_options)))
}

/// Handle `acp::Agent::list_sessions` in flat-session mode (`Prong` or `FreeHand`).
pub(crate) async fn handle_list_sessions(
    args: acp::ListSessionsRequest,
) -> Result<acp::ListSessionsResponse, acp::Error> {
    let mode = crate::freehand::effective_session_mode_fast(None);
    let sessions = list_sessions_for_mode(mode, args.cwd.as_deref(), 50);
    let rows: Vec<acp::SessionInfo> = sessions.into_iter().map(summary_to_acp_info).collect();
    Ok(acp::ListSessionsResponse::new(rows))
}

fn summary_to_acp_info(s: SessionSummary) -> acp::SessionInfo {
    let title = if s.title.trim().is_empty() {
        None
    } else {
        Some(s.title)
    };
    let updated_iso = chrono::DateTime::from_timestamp(s.asked_ts as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| s.created.clone());
    acp::SessionInfo::new(acp::SessionId::new(s.id), PathBuf::from(s.cwd))
        .title(title)
        .updated_at(Some(updated_iso))
}

/// Handle `acp::Agent::prompt` in FreeHand mode — streams live deltas, bash tool calls,
/// results, harness notes, and per-turn meter straight into Prong's Minimal TUI / headless emitter.
pub(crate) async fn handle_prompt(
    agent: &MvpAgent,
    arguments: acp::PromptRequest,
) -> Result<acp::PromptResponse, acp::Error> {
    let sid = arguments.session_id.clone();
    let prompt_id = extract_meta_str(arguments.meta.as_ref(), "promptId")
        .or_else(|| extract_meta_str(arguments.meta.as_ref(), "prompt_id"))
        .map(str::to_owned);
    let mode = agent.active_session_mode();

    // Immediately acknowledge acceptance of `promptId` so the pager / headless `PromptAckWatch`
    // (10s soft notice / 120s hard cancel deadline) disarms at t=0ms instead of cancelling
    // long-running multi-tool turns at 120s. An empty `UserMessageChunk` triggers
    // `ack_prompt_from_update` / `headless_ack_signal` and is otherwise a no-op in both UIs.
    if let Some(ref pid) = prompt_id {
        let ack_notif = acp::SessionNotification::new(
            sid.clone(),
            acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
                acp::TextContent::new(String::new()),
            ))),
        )
        .meta(json!({ "promptId": pid }).as_object().cloned());
        let _ = agent.gateway.session_notification(ack_notif).await;
    }

    let mut prompt_parts = Vec::new();
    for block in &arguments.prompt {
        if let acp::ContentBlock::Text(t) = block {
            prompt_parts.push(t.text.clone());
        }
    }
    let mut user_text = prompt_parts.join("\n");

    // Handle `/goal` command natively in default `prong` mode (backed by the `update_goal` tool
    // and `.state/goal.json`). Status/pause/resume/clear never materialize an empty session.
    if mode == SessionMode::Prong
        && let Some(goal_arg) = parse_goal_slash_command(&user_text)
    {
        match handle_prong_goal_command(agent, &sid, goal_arg).await? {
            GoalCommandOutcome::Replied(reply) => {
                let notif = acp::SessionNotification::new(
                    sid.clone(),
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(reply)),
                    )),
                );
                let _ = agent.gateway.session_notification(notif).await;
                let meta = json!({ "sessionMode": mode.as_str() });
                return Ok(
                    acp::PromptResponse::new(acp::StopReason::EndTurn)
                        .meta(meta.as_object().cloned()),
                );
            }
            GoalCommandOutcome::LaunchTurn(prompt_for_model) => {
                user_text = prompt_for_model;
            }
        }
    }

    let handle = agent
        .freehand_host
        .ensure_materialized(agent, &sid)
        .await?
        .ok_or_else(|| acp::Error::invalid_params().data("unknown session id"))?;

    let cancel = CancellationToken::new();
    let turn_ctrl = agent.freehand_host.turn_control_for(sid.0.as_ref());
    let prompt_start_epoch = turn_ctrl.borrow().cancel_epoch();
    // Claim user priority immediately (cancelling any active background wake so a real user
    // message never stalls behind a `<monitor-event>`), WITHOUT overwriting `wake_cancel`!
    let _user_guard = UserPromptSlotGuard::acquire(turn_ctrl.clone());

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<FreehandEvent>();
    let gw = agent.gateway.clone();
    let sid_for_stream = sid.clone();
    let pid_for_stream = prompt_id.clone();

    let pump_task = tokio::task::spawn_local(async move {
        let attach_pid = |mut obj: serde_json::Map<String, Value>| {
            if let Some(ref pid) = pid_for_stream {
                obj.insert("promptId".to_string(), json!(pid));
            }
            if obj.is_empty() { None } else { Some(obj) }
        };
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                FreehandEvent::TextDelta(delta) => {
                    let update = acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(delta)),
                    ));
                    let notif = acp::SessionNotification::new(sid_for_stream.clone(), update)
                        .meta(attach_pid(serde_json::Map::new()));
                    let _ = gw.session_notification(notif).await;
                }
                FreehandEvent::ReasoningDelta {
                    delta,
                    stream_start_ms,
                } => {
                    let update = acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(delta)),
                    ));
                    let mut meta = serde_json::Map::new();
                    meta.insert("streamStartMs".to_string(), json!(stream_start_ms));
                    meta.insert(
                        "agentTimestampMs".to_string(),
                        json!(chrono::Utc::now().timestamp_millis()),
                    );
                    let notif = acp::SessionNotification::new(sid_for_stream.clone(), update)
                        .meta(attach_pid(meta));
                    let _ = gw.session_notification(notif).await;
                }
                FreehandEvent::TextComplete(_) => {}
                FreehandEvent::ToolCall { call_id, command } => {
                    let short: String = command.chars().take(60).collect();
                    let tc = acp::ToolCall::new(
                        acp::ToolCallId::new(call_id),
                        format!("bash: {short}"),
                    )
                    .kind(acp::ToolKind::Execute)
                    .status(acp::ToolCallStatus::InProgress)
                    .raw_input(json!({ "command": command }));
                    let notif = acp::SessionNotification::new(
                        sid_for_stream.clone(),
                        acp::SessionUpdate::ToolCall(tc),
                    )
                    .meta(attach_pid(serde_json::Map::new()));
                    let _ = gw.session_notification(notif).await;
                }
                FreehandEvent::ToolResult {
                    call_id,
                    exit_code,
                    output_preview,
                } => {
                    let status = if exit_code == 0 {
                        acp::ToolCallStatus::Completed
                    } else {
                        acp::ToolCallStatus::Failed
                    };
                    let rendered = if output_preview.is_empty() {
                        format!("[exit {exit_code}]")
                    } else {
                        format!("{output_preview}\n[exit {exit_code}]")
                    };
                    let fields = acp::ToolCallUpdateFields::new()
                        .status(status)
                        .content(vec![acp::ToolCallContent::Content(acp::Content::new(
                            acp::ContentBlock::Text(acp::TextContent::new(rendered)),
                        ))])
                        .raw_output(json!({
                            "exit_code": exit_code,
                            "output": output_preview,
                        }));
                    let update = acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                        acp::ToolCallId::new(call_id),
                        fields,
                    ));
                    let notif = acp::SessionNotification::new(sid_for_stream.clone(), update)
                        .meta(attach_pid(serde_json::Map::new()));
                    let _ = gw.session_notification(notif).await;
                }
                FreehandEvent::HarnessNote(note) | FreehandEvent::Meter(note) => {
                    send_harness_note_ext(&gw, &sid_for_stream, note, false).await;
                }
            }
        }
    });

    let max_rounds = agent
        .cfg
        .borrow()
        .cli_agent_overrides
        .max_turns
        .map(|n| n as usize);

    let (turn_res, usage_snapshot) = {
        let mut fh_guard = handle.lock().await;
        // If the user hit Ctrl+C while this prompt was waiting for a preempted wake to unwind,
        // honour the cancellation immediately instead of starting a new turn.
        if turn_ctrl.borrow().cancel_epoch() != prompt_start_epoch {
            cancel.cancel();
            let usage = build_prompt_usage(&fh_guard);
            (
                Ok(crate::freehand::runtime::TurnOutcome {
                    session_id: fh_guard.session_id.clone(),
                    reply: String::new(),
                    turns_total: fh_guard.meta.turn,
                    input_tokens: fh_guard.meta.input_tokens,
                    output_tokens: fh_guard.meta.output_tokens,
                    last_context_tokens: fh_guard.meta.last_context_tokens,
                    transcript_edits: fh_guard.meta.transcript_edits,
                    hit_max_rounds: false,
                }),
                usage,
            )
        } else {
            // Install `user_cancel` only after acquiring the lock so `Ctrl+C` always targets the
            // actual active turn and can never clobber an in-flight background wake's cancel token.
            turn_ctrl
                .borrow_mut()
                .set_user_cancel(Some(cancel.clone()));
            broadcast_freehand_queue_changed(
                &agent.gateway,
                &sid,
                prompt_id.clone(),
                Some(user_text.clone()),
                Some("prompt".to_string()),
            )
            .await;
            let res = fh_guard
                .run_user_turn(&user_text, max_rounds, cancel.clone(), |ev| {
                    let _ = ev_tx.send(ev);
                })
                .await;
            let usage = build_prompt_usage(&fh_guard);
            turn_ctrl.borrow_mut().set_user_cancel(None);
            (res, usage)
        }
    };
    drop(ev_tx);
    let _ = pump_task.await;
    drop(_user_guard);
    broadcast_freehand_queue_changed(&agent.gateway, &sid, None, None, None).await;

    match turn_res {
        Ok(outcome) => {
            let stop = if cancel.is_cancelled() {
                acp::StopReason::Cancelled
            } else if outcome.hit_max_rounds {
                acp::StopReason::MaxTurnRequests
            } else {
                acp::StopReason::EndTurn
            };
            let usage = usage_snapshot;
            let mut meta = json!({
                "usage": usage,
                "sessionMode": mode.as_str(),
                "transcriptEdits": outcome.transcript_edits,
            });
            if let Some(ref pid) = prompt_id
                && let Some(obj) = meta.as_object_mut()
            {
                obj.insert("promptId".to_string(), json!(pid));
            }
            Ok(acp::PromptResponse::new(stop).meta(meta.as_object().cloned()))
        }
        Err(err) => Err(acp::Error::internal_error().data(err.to_string())),
    }
}

/// Handle `set_session_model` in FreeHand / Prong mode (updates active session's model,
/// optional `_meta.contextWindow` selection & `config.json`).
pub(crate) async fn handle_set_model(
    agent: &MvpAgent,
    args: acp::SetSessionModelRequest,
) -> Result<acp::SetSessionModelResponse, acp::Error> {
    let requested_cw =
        resolve_freehand_switch_window(agent, args.model_id.0.as_ref(), args.meta.as_ref())?;

    if let Some(handle) = agent.freehand_host.get_session(&args.session_id) {
        let mut fh = handle.lock().await;
        let effort = fh.endpoint.reasoning_effort.clone();
        let prev_model = fh.endpoint.model.clone();
        let prev_cw = fh.endpoint.context_window;
        let mut new_ep =
            resolve_agent_endpoint(agent, Some(args.model_id.0.as_ref()), effort.as_deref());
        if let Some(cw) = requested_cw {
            new_ep.context_window = Some(cw);
        } else if new_ep.model == prev_model
            && let Some(cw) = prev_cw.and_then(std::num::NonZeroU64::new)
            && catalog_supports_context_window(agent, &new_ep.model, cw)
        {
            new_ep.context_window = Some(cw.get());
        }
        fh.endpoint = new_ep.clone();
        agent
            .freehand_host
            .update_live_endpoint(&args.session_id, new_ep.clone());
        fh.sync_toolkit_endpoint().await;
        let _ = atomic_write_json(
            &fh.session_dir.join("config.json"),
            &new_ep.sanitized_for_disk(&fh.cwd),
        );
        return Ok(acp::SetSessionModelResponse::new());
    }
    if agent
        .freehand_host
        .update_pending(&args.session_id, |p| {
            let effort = p.endpoint.reasoning_effort.clone();
            let prev_model = p.endpoint.model.clone();
            let prev_cw = p.endpoint.context_window;
            let mut new_ep =
                resolve_agent_endpoint(agent, Some(args.model_id.0.as_ref()), effort.as_deref());
            if let Some(cw) = requested_cw {
                new_ep.context_window = Some(cw);
            } else if new_ep.model == prev_model
                && let Some(cw) = prev_cw.and_then(std::num::NonZeroU64::new)
                && catalog_supports_context_window(agent, &new_ep.model, cw)
            {
                new_ep.context_window = Some(cw.get());
            }
            p.endpoint = new_ep;
        })
        .is_some()
    {
        return Ok(acp::SetSessionModelResponse::new());
    }
    Err(acp::Error::invalid_params().data("unknown FreeHand session id"))
}

/// Handle `set_session_config_option` (e.g. `/effort`, `/model`) in FreeHand mode.
pub(crate) async fn handle_set_config_option(
    agent: &MvpAgent,
    args: acp::SetSessionConfigOptionRequest,
) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
    let key = args.config_id.0.as_ref();
    let val = args
        .value
        .as_value_id()
        .map(|v| v.0.as_ref())
        .unwrap_or("");
    if let Some(handle) = agent.freehand_host.get_session(&args.session_id) {
        let mut fh = handle.lock().await;
        if key == "reasoning_effort" || key == "effort" {
            fh.endpoint.reasoning_effort = if val.is_empty() || val == "default" {
                None
            } else {
                Some(val.to_string())
            };
        } else if key == "model" {
            let effort = fh.endpoint.reasoning_effort.clone();
            fh.endpoint = resolve_agent_endpoint(agent, Some(val), effort.as_deref());
        }
        agent
            .freehand_host
            .update_live_endpoint(&args.session_id, fh.endpoint.clone());
        fh.sync_toolkit_endpoint().await;
        let _ = atomic_write_json(
            &fh.session_dir.join("config.json"),
            &fh.endpoint.sanitized_for_disk(&fh.cwd),
        );
        let (_models, config_options) = build_session_model_state(
            agent,
            &fh.endpoint.model,
            fh.endpoint.reasoning_effort.as_deref(),
            fh.endpoint.context_window,
        );
        let notif = acp::SessionNotification::new(
            args.session_id.clone(),
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(
                config_options.clone(),
            )),
        );
        let _ = agent.gateway.session_notification(notif).await;
        return Ok(acp::SetSessionConfigOptionResponse::new(config_options));
    }
    if let Some(updated) = agent.freehand_host.update_pending(&args.session_id, |p| {
        if key == "reasoning_effort" || key == "effort" {
            p.endpoint.reasoning_effort = if val.is_empty() || val == "default" {
                None
            } else {
                Some(val.to_string())
            };
        } else if key == "model" {
            let effort = p.endpoint.reasoning_effort.clone();
            p.endpoint = resolve_agent_endpoint(agent, Some(val), effort.as_deref());
        }
    }) {
        let (_models, config_options) = build_session_model_state(
            agent,
            &updated.endpoint.model,
            updated.endpoint.reasoning_effort.as_deref(),
            updated.endpoint.context_window,
        );
        let notif = acp::SessionNotification::new(
            args.session_id.clone(),
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(
                config_options.clone(),
            )),
        );
        let _ = agent.gateway.session_notification(notif).await;
        return Ok(acp::SetSessionConfigOptionResponse::new(config_options));
    }
    Err(acp::Error::invalid_params().data("unknown FreeHand session id"))
}

/// Handle FreeHand-specific ACP extension methods (`x.ai/session/*`, `x.ai/compact_conversation`,
/// `x.ai/rewind/*`). Returns `None` for non-session methods so `MvpAgent::ext_method` falls through
/// to shared Prong handlers (`x.ai/models/list`, `x.ai/getApiKey`, etc.).
pub(crate) async fn try_handle_ext_method(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Option<Result<acp::ExtResponse, acp::Error>> {
    let method = args.method.as_ref();
    match method {
        "x.ai/session/list" | "x.ai/sessions/list" => {
            Some(handle_ext_session_list(agent, args).await)
        }
        "x.ai/session/info" => Some(handle_ext_session_info(agent, args).await),
        "x.ai/session/usage" => Some(handle_ext_session_usage(agent, args).await),
        "x.ai/session/close" => Some(handle_ext_session_close(agent, args).await),
        "x.ai/session/rename" => Some(handle_ext_session_rename(agent, args).await),
        "x.ai/session/delete" => Some(handle_ext_session_delete(agent, args).await),
        "x.ai/session/fork" => Some(handle_ext_session_fork(agent, args).await),
        "x.ai/commands/list" => {
            let mode = agent.active_session_mode();
            let (commands, tools): (Value, Value) = if mode == SessionMode::Prong {
                (
                    json!([
                        {"name": "goal", "description": "Set, manage, or check an autonomous goal"},
                        {"name": "recap", "description": "Summarize where this session currently stands"},
                        {"name": "compact", "description": "Manually summarize older context (opt-in)"},
                        {"name": "context", "description": "Show context window usage and session stats"},
                        {"name": "session-info", "description": "Show session details"},
                    ]),
                    json!([
                        "run_terminal_cmd",
                        "read_file",
                        "search_replace",
                        "write",
                        "list_dir",
                        "grep",
                        "kill_task",
                        "kill_terminal_command",
                        "todo_write",
                        "update_goal",
                        "get_task_output",
                        "get_terminal_command_output",
                        "wait_tasks",
                        "task",
                        "send_subagent_message",
                        "ask_user_question",
                        "monitor"
                    ]),
                )
            } else {
                (
                    json!([
                        {"name": "compact", "description": "Manually summarize older context (opt-in)"},
                        {"name": "context", "description": "Show context window usage and session stats"},
                        {"name": "session-info", "description": "Show session details"},
                    ]),
                    json!(["bash"]),
                )
            };
            Some(crate::extensions::to_raw_response(&json!({
                "commands": commands,
                "tools": tools,
            })))
        }
        "x.ai/recap" => Some(handle_ext_recap(agent, args).await),
        m if m.starts_with("x.ai/compact_conversation") => {
            Some(handle_ext_compact(agent, args).await)
        }
        "x.ai/rewind/points" => Some(handle_ext_rewind_points(agent, args).await),
        "x.ai/rewind/execute" => Some(handle_ext_rewind_execute(agent, args).await),
        _ => None,
    }
}

async fn handle_ext_session_list(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get()).unwrap_or_else(|_| json!({}));
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(50);

    let list = list_sessions_for_mode(agent.active_session_mode(), cwd.as_deref(), limit);
    let sessions: Vec<Value> = list
        .into_iter()
        .map(|s| {
            let updated_iso = chrono::DateTime::from_timestamp(s.asked_ts as i64, 0)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_else(|| s.created.clone());
            let clean_title = s.title.trim().to_string();
            let title_val = if clean_title.is_empty() {
                Value::Null
            } else {
                Value::String(clean_title.clone())
            };
            json!({
                "sessionId": s.id,
                "cwd": s.cwd,
                "title": title_val,
                "summary": clean_title,
                "firstPrompt": title_val,
                "createdAt": s.created,
                "updatedAt": updated_iso,
                "_meta": {
                    "x.ai/session": {
                        "createdAt": s.created,
                        "source": "local",
                        "kind": "build",
                        "sessionMode": "freehand",
                        "turns": s.turns,
                    }
                }
            })
        })
        .collect();

    ExtMethodResult::success(json!({
        "sessions": sessions,
        "nextCursor": Value::Null,
        "_meta": {
            "x.ai/partial": { "conversations": false }
        }
    }))
    .to_ext_response()
    .map_err(|e| acp::Error::internal_error().data(e.to_string()))
}

fn build_prompt_usage_from_meta(
    meta: &crate::freehand::store::SessionMeta,
    model: &str,
) -> PromptUsage {
    let totals = PromptUsageModel {
        input_tokens: meta.input_tokens,
        output_tokens: meta.output_tokens,
        total_tokens: meta.input_tokens + meta.output_tokens,
        cached_read_tokens: meta.cached_tokens,
        cache_creation_tokens: meta.cache_write_tokens,
        reasoning_tokens: meta.reasoning_tokens,
        model_calls: meta.model_calls,
        ..Default::default()
    };
    let mut model_usage = indexmap::IndexMap::new();
    if !model.is_empty() && totals.total_tokens > 0 {
        model_usage.insert(model.to_string(), totals.clone());
    }
    PromptUsage {
        totals,
        model_usage,
        num_turns: meta.turn,
        usage_is_incomplete: false,
    }
}

fn build_prompt_usage(fh: &FreehandAgent) -> PromptUsage {
    build_prompt_usage_from_meta(&fh.meta, &fh.endpoint.model)
}

async fn handle_ext_session_info(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get()).unwrap_or_else(|_| json!({}));
    let sid_str = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| agent.freehand_host.first_session_id());

    let Some(sid_str) = sid_str else {
        return Err(acp::Error::resource_not_found(Some(
            "no active FreeHand session".into(),
        )));
    };
    let sid = acp::SessionId::new(sid_str);
    let (session_id, cwd, model, turns, last_ctx, context_total) =
        if let Some(handle) = agent.freehand_host.get_session(&sid) {
            if let Ok(fh) = handle.try_lock() {
                (
                    fh.session_id.clone(),
                    fh.cwd.to_string_lossy().to_string(),
                    fh.endpoint.model.clone(),
                    fh.meta.turn,
                    fh.meta.last_context_tokens,
                    fh.endpoint.context_window.unwrap_or(0),
                )
            } else if let Some(live) = agent.freehand_host.get_live_meta(&sid) {
                // Turn is actively holding the session lock; serve fresh counters from
                // `.state/meta.json` (persisted every round) so `/session-info` & `/context`
                // respond immediately mid-turn instead of blocking until turn completion.
                let meta = crate::freehand::store::read_meta(&live.session_dir);
                (
                    live.session_id,
                    live.cwd.to_string_lossy().to_string(),
                    live.endpoint.model,
                    meta.turn,
                    meta.last_context_tokens,
                    live.endpoint.context_window.unwrap_or(0),
                )
            } else {
                let fh = handle.lock().await;
                (
                    fh.session_id.clone(),
                    fh.cwd.to_string_lossy().to_string(),
                    fh.endpoint.model.clone(),
                    fh.meta.turn,
                    fh.meta.last_context_tokens,
                    fh.endpoint.context_window.unwrap_or(0),
                )
            }
        } else if let Some(pending) = agent.freehand_host.get_pending(&sid) {
            (
                pending.session_id,
                pending.cwd.to_string_lossy().to_string(),
                pending.endpoint.model,
                0,
                0,
                pending.endpoint.context_window.unwrap_or(0),
            )
        } else {
            return Err(acp::Error::resource_not_found(Some(
                "FreeHand session not found".into(),
            )));
        };
    let mut context = ContextInfo::from_notification(last_ctx, context_total);
    context.auto_compact_threshold_percent = 0; // Auto-compaction disabled in FreeHand mode

    let mode = agent.active_session_mode();
    let info_resp = SessionInfoResponse {
        session_id,
        cwd,
        data: SessionInfoData {
            agent_name: Some(mode.as_str().to_string()),
            model: Some(model.clone()),
            model_display_name: Some(model.clone()),
            resolved_model_id: Some(model),
            model_fingerprint: None,
            show_model_fingerprint: false,
            api_backend: Some("responses".to_string()),
            conversation_id: None,
            turns,
            turn_index: turns,
            context,
        },
    };
    ExtMethodResult::success(info_resp)
        .to_ext_response()
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))
}

async fn handle_ext_session_usage(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get()).unwrap_or_else(|_| json!({}));
    let sid_str = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| agent.freehand_host.first_session_id());

    let usage = match sid_str
        .map(acp::SessionId::new)
        .and_then(|sid| agent.freehand_host.get_session(&sid).map(|h| (sid, h)))
    {
        Some((sid, handle)) => {
            if let Ok(fh) = handle.try_lock() {
                build_prompt_usage(&fh)
            } else if let Some(live) = agent.freehand_host.get_live_meta(&sid) {
                let meta = crate::freehand::store::read_meta(&live.session_dir);
                build_prompt_usage_from_meta(&meta, &live.endpoint.model)
            } else {
                let fh = handle.lock().await;
                build_prompt_usage(&fh)
            }
        }
        None => PromptUsage::default(),
    };

    crate::extensions::to_raw_response(&SessionUsageResponse { usage })
}

async fn handle_ext_session_close(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get()).unwrap_or_else(|_| json!({}));
    if let Some(sid) = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
    {
        agent.freehand_host.remove_session(&acp::SessionId::new(sid));
    }
    ExtMethodResult::success(json!({ "closed": true }))
        .to_ext_response()
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))
}

async fn handle_ext_session_rename(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get())
        .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| acp::Error::invalid_params().data("sessionId required"))?;
    let reset_to_auto = params
        .get("resetToAuto")
        .or_else(|| params.get("reset_to_auto"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let session_id = acp::SessionId::new(sid.to_string());
    let mode = agent.active_session_mode();
    let _ = agent.freehand_host.ensure_materialized(agent, &session_id).await?;
    let dir = find_session_for_mode(mode, sid, None)
        .map_err(|e| acp::Error::resource_not_found(Some(e.to_string())))?;

    if reset_to_auto {
        clear_title(&dir).map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
        let notif = crate::extensions::notification::SessionNotification {
            session_id: session_id.clone(),
            update: crate::extensions::notification::SessionUpdate::SessionSummaryGenerated {
                session_summary: String::new(),
            },
            meta: Some(crate::extensions::notification::title_is_unpinned_meta()),
        };
        if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
            let ext = acp::ExtNotification::new("x.ai/session_notification", raw.into());
            let _ = agent.gateway.ext_notification(ext).await;
        }
        return crate::extensions::to_raw_response(&json!({
            "sessionId": sid,
            "title": "",
            "resetToAuto": true,
        }));
    }

    let title = params
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| acp::Error::invalid_params().data("title required"))?;
    set_title(&dir, title).map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
    let (notif, _info_update) = crate::session::summary::session_title_notifications(
        session_id,
        title,
        crate::session::summary::SessionTitleNotificationKind::Manual,
    );
    if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
        let ext = acp::ExtNotification::new("x.ai/session_notification", raw.into());
        let _ = agent.gateway.ext_notification(ext).await;
    }
    crate::extensions::to_raw_response(&json!({
        "sessionId": sid,
        "title": title,
    }))
}

async fn handle_ext_session_delete(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get())
        .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| acp::Error::invalid_params().data("sessionId required"))?;
    let sid_obj = acp::SessionId::new(sid);
    let was_pending = agent.freehand_host.get_pending(&sid_obj).is_some();
    agent.freehand_host.remove_session(&sid_obj);
    let mode = agent.active_session_mode();
    let removed = if was_pending {
        sid.to_owned()
    } else {
        delete_session_for_mode(mode, sid).map_err(|e| acp::Error::internal_error().data(e.to_string()))?
    };
    crate::extensions::to_raw_response(&json!({
        "deleted": true,
        "sessionId": removed,
    }))
}

async fn handle_ext_session_fork(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let req: ForkSessionRequest = crate::extensions::parse_params(args)?;
    if agent
        .freehand_host
        .get_pending(&acp::SessionId::new(req.source_session_id.clone()))
        .is_some()
    {
        return Err(acp::Error::invalid_params()
            .data("cannot fork an empty FreeHand session before sending a prompt"));
    }
    let mode = agent.active_session_mode();
    let src_dir = find_session_for_mode(
        mode,
        &req.source_session_id,
        Some(std::path::Path::new(&req.source_cwd)),
    )
    .map_err(|e| acp::Error::resource_not_found(Some(e.to_string())))?;
    let new_cwd_opt = if req.new_cwd.trim().is_empty() {
        None
    } else {
        Some(std::path::Path::new(&req.new_cwd))
    };
    let new_dir = fork_session_with_options_in(
        &flat_sessions_root_for(mode),
        &src_dir,
        req.new_session_id.as_deref(),
        req.target_prompt_index,
        new_cwd_opt,
        req.new_model_id.as_deref(),
    )
    .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;
    let new_id = new_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let persisted_cwd = crate::freehand::store::read_manifest(&new_dir)
        .map(|m| m.cwd)
        .unwrap_or_else(|_| req.new_cwd.clone());
    let copied_items = read_transcript_items(&new_dir).map(|v| v.len()).unwrap_or(0);
    let resp = ForkSessionResponse {
        new_session_id: new_id,
        chat_messages_copied: copied_items,
        updates_copied: 0,
        plan_state_copied: false,
        new_cwd: persisted_cwd,
        parent_session_id: req.source_session_id,
        new_model_id: req.new_model_id,
    };
    crate::extensions::to_raw_response(&resp)
}

async fn handle_ext_compact(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let req: CompactConversationRequest = crate::extensions::parse_params(args)?;
    let sid = acp::SessionId::new(req.session_id);
    if agent.freehand_host.get_pending(&sid).is_some() {
        return crate::extensions::to_raw_response(&CompactConversationResponse {});
    }
    let handle = agent
        .freehand_host
        .get_session(&sid)
        .ok_or_else(|| acp::Error::resource_not_found(Some("FreeHand session not found".into())))?;
    let msg = {
        let mut fh = handle.lock().await;
        fh.compact_now(None)
            .await
            .map_err(|e| acp::Error::internal_error().data(e.to_string()))?
    };
    send_harness_note_ext(&agent.gateway, &sid, format!("[harness] {msg}"), false).await;
    crate::extensions::to_raw_response(&CompactConversationResponse {})
}

async fn handle_ext_rewind_points(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get())
        .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| acp::Error::invalid_params().data("sessionId required"))?;
    let sid_obj = acp::SessionId::new(sid);
    if agent.freehand_host.get_pending(&sid_obj).is_some() {
        return crate::extensions::to_raw_response(&RewindPointsResponse {
            rewind_points: Vec::new(),
        });
    }
    let handle = agent
        .freehand_host
        .get_session(&sid_obj)
        .ok_or_else(|| acp::Error::resource_not_found(Some("FreeHand session not found".into())))?;
    let fh = handle.lock().await;
    let snaps = crate::freehand::snapshots::WorkspaceSnapshots::new(&fh.session_dir, &fh.cwd);
    let checkpoints = snaps.list_checkpoints();
    let msgs = read_messages(&fh.session_dir);

    // Anchor rewind points on `messages.json` (each entry carries its exact snapshot `commit` SHA),
    // falling back to `snapshots.json` for legacy/upstream sessions without `messages.json`.
    let points: Vec<RewindPointInfo> = if !msgs.is_empty() {
        msgs.into_iter()
            .enumerate()
            .map(|(idx, m)| {
                let created_at = chrono::DateTime::from_timestamp(m.time as i64, 0)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_default();
                let matching_cp = m
                    .commit
                    .as_deref()
                    .and_then(|sha| checkpoints.iter().find(|c| c.commit == sha));
                let has_file_changes = matching_cp.is_some();
                let preview = m
                    .text
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| {
                        matching_cp
                            .filter(|c| !c.label.is_empty())
                            .map(|c| c.label.clone())
                    });
                RewindPointInfo {
                    prompt_index: idx,
                    created_at,
                    num_file_snapshots: usize::from(has_file_changes),
                    has_file_changes,
                    prompt_preview: preview,
                }
            })
            .collect()
    } else {
        checkpoints
            .into_iter()
            .enumerate()
            .map(|(idx, cp)| {
                let created_at = chrono::DateTime::from_timestamp(cp.time as i64, 0)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_default();
                RewindPointInfo {
                    prompt_index: idx,
                    created_at,
                    num_file_snapshots: 1,
                    has_file_changes: true,
                    prompt_preview: (!cp.label.is_empty()).then_some(cp.label),
                }
            })
            .collect()
    };

    crate::extensions::to_raw_response(&RewindPointsResponse {
        rewind_points: points,
    })
}

async fn handle_ext_rewind_execute(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    let params: Value = serde_json::from_str(args.params.get())
        .map_err(|e| acp::Error::invalid_params().data(e.to_string()))?;
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| acp::Error::invalid_params().data("sessionId required"))?;
    let target_idx = params
        .get("targetPromptIndex")
        .or_else(|| params.get("target_prompt_index"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .ok_or_else(|| acp::Error::invalid_params().data("targetPromptIndex required"))?;

    let mode: RewindMode = params
        .get("mode")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(RewindMode::All);

    let handle = agent
        .freehand_host
        .get_session(&acp::SessionId::new(sid))
        .ok_or_else(|| acp::Error::resource_not_found(Some("FreeHand session not found".into())))?;
    let mut fh = handle.lock().await;
    let prompt_text = if matches!(mode, RewindMode::All | RewindMode::ConversationOnly) {
        read_messages(&fh.session_dir)
            .get(target_idx)
            .and_then(|m| m.text.clone())
    } else {
        None
    };
    // Prong rewind uses 0-based prompt_index; snapshots.rewind_to uses 1-based index.
    let summary = fh
        .rewind_with_mode(Some(target_idx + 1), mode)
        .map_err(|e| acp::Error::internal_error().data(e.to_string()))?;

    let resp = RewindResponse {
        success: true,
        target_prompt_index: target_idx,
        mode,
        reverted_files: summary.reverted_paths,
        clean_files: Vec::new(),
        conflicts: Vec::new(),
        prompt_text,
        error: None,
    };
    crate::extensions::to_raw_response(&resp)
}

// ---------------------------------------------------------------------------
// `/recap` (`x.ai/recap`) & `/goal` support for default `prong` mode
// ---------------------------------------------------------------------------

async fn handle_ext_recap(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    if agent.active_session_mode() != SessionMode::Prong
        || !agent.cfg.borrow().is_session_recap_enabled()
    {
        return crate::extensions::to_raw_response(&json!({ "ok": true, "disabled": true }));
    }

    let params: Value = serde_json::from_str(args.params.get()).unwrap_or_else(|_| json!({}));
    let sid_str = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| agent.freehand_host.first_session_id())
        .ok_or_else(|| acp::Error::invalid_params().data("sessionId required"))?;
    let auto = params
        .get("auto")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sid = acp::SessionId::new(sid_str);

    let gw = agent.gateway.clone();
    let emit_xai = |gw: xai_acp_lib::AcpAgentGatewaySender,
                    sid: acp::SessionId,
                    update: crate::extensions::notification::SessionUpdate| async move {
        let notif = crate::extensions::notification::SessionNotification {
            session_id: sid,
            update,
            meta: None,
        };
        if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
            let ext = acp::ExtNotification::new("x.ai/session_notification", raw.into());
            let _ = gw.ext_notification(ext).await;
        }
    };

    let Some(handle) = agent.freehand_host.get_session(&sid) else {
        if !auto {
            emit_xai(
                gw,
                sid,
                crate::extensions::notification::SessionUpdate::SessionRecapUnavailable,
            )
            .await;
        }
        return crate::extensions::to_raw_response(&json!({ "ok": true }));
    };

    let (endpoint, items_snapshot) = if let Ok(fh) = handle.try_lock() {
        (fh.endpoint.clone(), fh.items.clone())
    } else if let Some(live) = agent.freehand_host.get_live_meta(&sid) {
        let items = read_transcript_items(&live.session_dir).unwrap_or_default();
        (live.endpoint, items)
    } else {
        let fh = handle.lock().await;
        (fh.endpoint.clone(), fh.items.clone())
    };

    let transcript_excerpt = {
        let mut lines = Vec::new();
        let mut assistant_turns = 0usize;
        for item in items_snapshot.iter().rev().take(24).rev() {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "user" && crate::freehand::store::is_real_user_message(item) {
                let txt = extract_item_text(item);
                let short: String = txt.trim().chars().take(300).collect();
                if !short.is_empty() {
                    lines.push(format!("User: {short}"));
                }
            } else if role == "assistant" {
                let txt = extract_item_text(item);
                let short: String = txt.trim().chars().take(300).collect();
                if !short.is_empty() {
                    assistant_turns += 1;
                    lines.push(format!("Assistant: {short}"));
                }
            }
        }
        if assistant_turns == 0 {
            if !auto {
                emit_xai(
                    gw,
                    sid,
                    crate::extensions::notification::SessionUpdate::SessionRecapUnavailable,
                )
                .await;
            }
            return crate::extensions::to_raw_response(&json!({ "ok": true }));
        }
        lines.join("\n")
    };

    // Fire-and-forget read-only side-query; never mutates `transcript.json`.
    tokio::task::spawn_local(async move {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(45))
            .build()
            .unwrap_or_default();
        let instructions = "You are summarizing a coding agent session for a quick 'where was I' recap. \
            Respond with one crisp plain-text summary (1-2 sentences, <= 45 words) covering what was done and the current state. No markdown headings or bullets.";
        let res = crate::freehand::runtime::call_responses_text_side_query(
            &http,
            &endpoint,
            instructions,
            &transcript_excerpt,
        )
        .await;
        match res {
            Ok(raw) if !raw.trim().is_empty() => {
                let summary = raw.trim().replace('\n', " ");
                emit_xai(
                    gw,
                    sid,
                    crate::extensions::notification::SessionUpdate::SessionRecap { summary, auto },
                )
                .await;
            }
            _ => {
                if !auto {
                    emit_xai(
                        gw,
                        sid,
                        crate::extensions::notification::SessionUpdate::SessionRecapUnavailable,
                    )
                    .await;
                }
            }
        }
    });

    crate::extensions::to_raw_response(&json!({ "ok": true }))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProngGoalState {
    pub objective: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_note: Option<String>,
}

enum GoalCommandOutcome {
    Replied(String),
    LaunchTurn(String),
}

fn parse_goal_slash_command(input: &str) -> Option<&str> {
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("/goal") {
        Some("")
    } else if let Some(rest) = trimmed.strip_prefix("/goal")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        Some(rest.trim())
    } else {
        None
    }
}

pub(crate) fn load_prong_goal(session_dir: &std::path::Path) -> Option<ProngGoalState> {
    let path = session_dir.join(".state").join("goal.json");
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub(crate) fn save_prong_goal(session_dir: &std::path::Path, state: Option<&ProngGoalState>) {
    let path = session_dir.join(".state").join("goal.json");
    match state {
        Some(s) => {
            let _ = atomic_write_json(&path, s);
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

async fn handle_prong_goal_command(
    agent: &MvpAgent,
    sid: &acp::SessionId,
    arg: &str,
) -> Result<GoalCommandOutcome, acp::Error> {
    let lower = arg.to_ascii_lowercase();
    match lower.as_str() {
        "" | "status" => {
            let msg = match agent.freehand_host.get_session(sid) {
                Some(h) => {
                    let fh = h.lock().await;
                    match load_prong_goal(&fh.session_dir) {
                        Some(g) => match g.last_note {
                            Some(note) => format!("Goal ({}): {} — {}", g.status, g.objective, note),
                            None => format!("Goal ({}): {}", g.status, g.objective),
                        },
                        None => "No active goal. Use `/goal <objective>` to set one.".to_string(),
                    }
                }
                None => "No active goal. Use `/goal <objective>` to set one.".to_string(),
            };
            Ok(GoalCommandOutcome::Replied(msg))
        }
        "pause" => {
            let msg = match agent.freehand_host.get_session(sid) {
                Some(h) => {
                    let fh = h.lock().await;
                    if let Some(mut g) = load_prong_goal(&fh.session_dir) {
                        g.status = "paused".to_string();
                        save_prong_goal(&fh.session_dir, Some(&g));
                        format!("Goal paused: {}", g.objective)
                    } else {
                        "No active goal to pause.".to_string()
                    }
                }
                None => "No active goal to pause.".to_string(),
            };
            Ok(GoalCommandOutcome::Replied(msg))
        }
        "resume" => {
            let msg = match agent.freehand_host.get_session(sid) {
                Some(h) => {
                    let fh = h.lock().await;
                    if let Some(mut g) = load_prong_goal(&fh.session_dir) {
                        g.status = "active".to_string();
                        save_prong_goal(&fh.session_dir, Some(&g));
                        return Ok(GoalCommandOutcome::LaunchTurn(format!(
                            "Resume working on the active goal: {}\n\nUse the `update_goal` tool to report progress and mark completion when done.",
                            g.objective
                        )));
                    } else {
                        "No paused goal to resume.".to_string()
                    }
                }
                None => "No paused goal to resume.".to_string(),
            };
            Ok(GoalCommandOutcome::Replied(msg))
        }
        "clear" => {
            if let Some(h) = agent.freehand_host.get_session(sid) {
                let fh = h.lock().await;
                save_prong_goal(&fh.session_dir, None);
            }
            Ok(GoalCommandOutcome::Replied("Goal cleared.".to_string()))
        }
        _ => {
            let objective = arg.trim().to_string();
            let handle = agent
                .freehand_host
                .ensure_materialized(agent, sid)
                .await?
                .ok_or_else(|| acp::Error::invalid_params().data("unknown session id"))?;
            {
                let fh = handle.lock().await;
                let state = ProngGoalState {
                    objective: objective.clone(),
                    status: "active".to_string(),
                    last_note: None,
                };
                save_prong_goal(&fh.session_dir, Some(&state));
            }
            Ok(GoalCommandOutcome::LaunchTurn(format!(
                "Goal: {objective}\n\nWork autonomously toward this goal using the available tools, and call `update_goal` to log milestones and mark the goal completed when finished."
            )))
        }
    }
}
