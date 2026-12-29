//! Prong default-mode 17-tool bridge + Grok security review (`PermissionHandle` + Auto-review).
//!
//! Used exclusively by [`crate::freehand::SessionMode::Prong`] (default `prong`, `~/.prong/sessions/`).
//! Keeps `--freehand` (`~/.freehand/sessions/`) 100% pure single-`bash` and upstream-compatible while
//! giving Prong's default mode:
//! - All 17 pure-local Grok tools via [`xai_grok_tools::bridge::ToolBridge`]
//! - Full Grok permission policy (`--allow`/`--deny`, `config.toml`, `GatePreflight`, `AcpPrompter`)
//! - Live Auto-review LLM classifier side-query backed by the active OpenAI Responses endpoint
//! - Native subagent execution (`task`, `send_subagent_message`, `get_task_output`, `kill_task`, `wait_tasks`)
//! - Interactive `ask_user_question` and `todo_write` ACP notifications

use crate::freehand::FreehandEndpointConfig;
use crate::freehand::runtime::{
    ClassifierQueryHints, FreehandAgent, call_responses_classifier_query,
};
use crate::freehand::store::{
    atomic_write_json, create_session_for_mode_in, extract_item_text, read_transcript_items,
    validate_session_id,
};
use crate::freehand::SessionMode;
use crate::session::acp_conversion::{acp_plan_update, acp_tool_update};
use xai_grok_workspace::resolution as permission_resolution;
use agent_client_protocol::{self as acp, Client as _};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use xai_acp_lib::AcpAgentGatewaySender as GatewaySender;
use xai_grok_tools::bridge::ToolBridge;
use xai_grok_tools::computer::local::{LocalFs, LocalTerminalBackend};
use xai_grok_tools::implementations::grok_build::ask_user_question::{
    AskUserQuestionExtRequest, AskUserQuestionExtResponse, AskUserQuestionMode,
    types::{UserQuestionError, UserQuestionRequest, UserQuestionResponse, UserQuestionSender},
};
use xai_grok_tools::implementations::grok_build::task::backend::{
    ChannelBackend, SubagentBackendResource,
};
use xai_grok_tools::implementations::grok_build::task::coordinator::{
    ActiveMessageAdmission, ChildCompletion, ChildControl, ChildRunOutput, ChildRunRequest,
    ChildRunner, CoordinatorConfig, SendBoxFuture, SubagentCoordinator, SubagentProgress,
};
use xai_grok_tools::implementations::grok_build::task::root_control::NoRootControl;
use xai_grok_tools::implementations::grok_build::task::types::{
    ActiveAgentMessageDelivery, SessionIdResource, SubagentDepthCounter, SubagentDescribeOutcome,
    SubagentResult, SubagentValidateTypeOutcome,
};
use xai_grok_tools::implementations::grok_build::update_goal::{
    GoalUpdateHandle, RejectReason, UpdateGoalAck, UpdateGoalEnvelope,
};
use xai_grok_tools::implementations::{grok_build, opencode};
use xai_grok_tools::notification::types::{ToolNotification, ToolNotificationHandle};
use xai_grok_tools::registry::types::{
    SessionContext, SubagentSessionResources, ToolConfig, ToolServerConfig,
};
use xai_grok_tools::types::ToolInput;
use xai_grok_tools::types::definition::ToolDefinition;
use xai_grok_tools::types::output::ToolOutput;
use xai_grok_tools::types::tool::ToolKind;
use xai_grok_workspace::permission::auto_mode::{
    ClassifierMessage, ClassifierTurn, LlmPermissionClassifier,
};
use xai_grok_workspace::permission::types::{
    AccessKind, ClientType, Decision, PermissionConfig, PermissionEvent, PermissionRequest,
    PermissionRule, RequestPathContext,
};
use xai_grok_workspace::permission::{PermissionHandle, spawn_permission_manager_with_pin};

const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;
const CLASSIFIER_TURN_MAX_LEN: usize = xai_grok_workspace::permission::CLASSIFIER_TURN_MAX_LEN;
const CLASSIFIER_USER_TURN_MAX_LEN: usize =
    xai_grok_workspace::permission::CLASSIFIER_USER_TURN_MAX_LEN;
const CLASSIFIER_SUMMARY_TURN_MAX_LEN: usize =
    xai_grok_workspace::permission::CLASSIFIER_SUMMARY_TURN_MAX_LEN;
const FREEHAND_COMPACTION_PREFIX: &str =
    "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
const FREEHAND_COMPACTION_SUFFIX: &str = "\n</summary>";
const LEGACY_COMPACTION_PREFIX: &str =
    "This session is being continued from a previous conversation that ran out of context.";
/// Bound restored pre-compaction user prompts from `messages.json` so long interactive sessions
/// keep constant classifier latency while always preserving initial authorizations + recent steering.
const RESTORE_FIRST_USER_PROMPTS: usize = 2;
const RESTORE_RECENT_USER_PROMPTS: usize = 6;
const MAX_RESTORED_USER_BYTES: usize = 12 * 1024;
/// Keep all real user prompts forever while bounding projected `AssistantToolUse` history to the
/// most recent window so multi-hundred-turn sessions never bloat classifier prompts into timeouts.
pub const MAX_CLASSIFIER_TOOL_TURNS: usize = 32;

/// Synthetic wake request emitted when a background bash task, monitor, or background
/// subagent finishes so the parent Prong session automatically resumes the conversation.
#[derive(Debug, Clone)]
pub(crate) struct BackgroundWakeEvent {
    pub prompt_id: String,
    pub message: String,
    /// Originating background task/subagent ID when this wake is a completion notice.
    /// Checked against `ReportedTaskCompletions` right before running the wake turn so a task
    /// already consumed via `get_task_output`/`wait_tasks`/`kill_task` never fires a stale wake.
    pub task_id: Option<String>,
    /// Monotonic enqueue timestamp used to drop stale wakes that were queued before a user `Ctrl+C`.
    pub enqueued_at: Instant,
    /// Shared exactly-once delivery claim for `MonitorEvent` notifications: set to `true` when
    /// injected mid-turn between tool rounds (so `spawn_wake_loop` skips it) or when claimed by
    /// `spawn_wake_loop` while idle (or dropped on `Ctrl+C`).
    pub delivered: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// Buffered `<monitor-event>` waiting to be drained between tool rounds of an active turn.
struct PendingMonitorEvent {
    message: String,
    delivered: Arc<std::sync::atomic::AtomicBool>,
}

const MAX_PENDING_MID_TURN_MONITOR_EVENTS: usize = 64;

/// Construction parameters for [`ProngToolkit`].
pub(crate) struct ProngToolkitOptions {
    pub session_id: acp::SessionId,
    pub cwd: PathBuf,
    pub session_dir: PathBuf,
    pub endpoint: FreehandEndpointConfig,
    pub gateway: Option<GatewaySender>,
    pub interactive: bool,
    pub yolo_mode: bool,
    pub permission_mode_hint: Option<String>,
    pub cli_permission_rules: Vec<PermissionRule>,
    /// Optional pre-existing [`PermissionHandle`] (reused by child subagents).
    pub inherited_permissions: Option<PermissionHandle>,
    pub subagent_depth: u32,
    /// Optional wake sink for auto-waking the parent session when a background task/subagent finishes.
    pub wake_tx: Option<mpsc::UnboundedSender<BackgroundWakeEvent>>,
}

/// Result of executing one tool call through [`ProngToolkit`].
#[derive(Debug, Clone)]
pub(crate) struct ToolExecOutcome {
    pub output_text: String,
    pub exit_code: i32,
    pub preview: String,
    pub denied: bool,
    pub permission_event: Option<PermissionEvent>,
}

/// Live counters updated by a child subagent's [`ProngToolkit`] for periodic `SubagentProgress` ticks.
#[derive(Default)]
struct ChildLiveStats {
    tool_calls: u32,
    tools_used: Vec<String>,
}

/// Active 17-tool registry + Grok security review handle attached to a `SessionMode::Prong` session.
pub(crate) struct ProngToolkit {
    session_id: acp::SessionId,
    cwd: PathBuf,
    session_dir: PathBuf,
    gateway: Option<GatewaySender>,
    bridge: ToolBridge,
    permissions: PermissionHandle,
    endpoint: Arc<RwLock<FreehandEndpointConfig>>,
    cached_schemas: Vec<Value>,
    project_instructions: Option<String>,
    live_stats: Option<Arc<parking_lot::Mutex<ChildLiveStats>>>,
    /// Queue of urgent `<monitor-event>` notifications drained between tool rounds (matching
    /// `--grok`'s `NotificationPriority::Next` mid-turn injection) and coordinated with
    /// `spawn_wake_loop` via each event's atomic `delivered` flag for exactly-once delivery.
    mid_turn_monitor_queue: Arc<parking_lot::Mutex<std::collections::VecDeque<PendingMonitorEvent>>>,
    /// True when this toolkit belongs to a child subagent sharing the parent's `PermissionHandle`.
    /// Child subagents must never overwrite the parent's authentic first-party user transcript
    /// on the shared classifier.
    is_subagent: bool,
}

/// Build the `ToolServerConfig` enabling all 17 pure-local Grok tools.
pub(crate) fn build_seventeen_tool_server_config() -> ToolServerConfig {
    build_tool_server_config_for_session(false)
}

/// Build the `ToolServerConfig` for a root or child-subagent Prong session.
/// Mirrors `--grok`: child subagents never receive `ask_user_question` (they report
/// missing information back to the parent session instead of opening concurrent user modals).
pub(crate) fn build_tool_server_config_for_session(is_subagent: bool) -> ToolServerConfig {
    let mut tools = vec![
        ToolConfig::for_tool::<grok_build::BashTool>(),
        ToolConfig::for_tool::<grok_build::ReadFileTool>(),
        ToolConfig::for_tool::<grok_build::SearchReplaceTool>(),
        ToolConfig::for_tool::<opencode::OpenCodeWriteTool>(),
        ToolConfig::for_tool::<grok_build::ListDirTool>(),
        ToolConfig::for_tool::<grok_build::GrepTool>(),
        ToolConfig::for_tool::<grok_build::KillTaskTool>(),
        ToolConfig::for_tool::<grok_build::KillTerminalCommandTool>(),
        ToolConfig::for_tool::<grok_build::TodoWriteTool>(),
        ToolConfig::for_tool::<grok_build::UpdateGoalTool>(),
        ToolConfig::for_tool::<grok_build::TaskOutputTool>(),
        ToolConfig::for_tool::<grok_build::GetTerminalCommandOutputTool>(),
        ToolConfig::for_tool::<grok_build::WaitTasksTool>(),
        ToolConfig::for_tool::<grok_build::TaskTool>(),
        ToolConfig::for_tool::<grok_build::SendSubagentMessageTool>(),
        ToolConfig::for_tool::<grok_build::MonitorTool>(),
    ];
    if !is_subagent {
        tools.push(ToolConfig::for_tool::<grok_build::AskUserQuestionTool>());
    }
    ToolServerConfig {
        tools,
        behavior_preset: None,
    }
}

/// Convert `xai-grok-tools` [`ToolDefinition`] entries into OpenAI Responses API function tool schemas.
pub(crate) fn tool_definitions_to_responses_schemas(defs: &[ToolDefinition]) -> Vec<Value> {
    defs.iter()
        .map(|d| {
            json!({
                "type": "function",
                "name": d.function.name,
                "description": d.function.description.clone().unwrap_or_default(),
                "parameters": d.function.parameters,
                "strict": false,
            })
        })
        .collect()
}

/// Discover `AGENTS.md` and `.prong/rules/*.md` instructions for default `prong` mode.
pub async fn discover_prong_agents_md(cwd: &std::path::Path) -> Option<String> {
    let configs = xai_grok_agent::prompt::agents_md::read_agents_config_with_paths(
        &cwd.to_string_lossy(),
        xai_grok_config::compat::CompatConfig::default(),
        &Default::default(),
        true,
    )
    .await;
    xai_grok_agent::prompt::agents_md::format_agents_md_section(&configs)
}

fn strip_system_reminder_tags(section: &str) -> String {
    section
        .trim()
        .trim_start_matches("<system-reminder>")
        .trim_end_matches("</system-reminder>")
        .trim()
        .to_string()
}

/// Standalone helper used by unit tests to verify all 17 Grok tool schemas build cleanly.
pub async fn build_default_prong_tool_schemas(cwd: PathBuf, session_dir: PathBuf) -> Result<Vec<Value>> {
    let (notif_tx, _notif_rx) = mpsc::unbounded_channel();
    let bridge = ToolBridge::finalize_builder(
        ToolBridge::get_builder(),
        build_seventeen_tool_server_config(),
        SessionContext {
            backend: Arc::new(LocalTerminalBackend::new_local(Default::default())),
            fs: Arc::new(LocalFs),
            cwd,
            session_folder: session_dir.clone(),
            session_env: Arc::new(HashMap::new()),
            notification_handle: ToolNotificationHandle::new(notif_tx),
            owner_session_id: None,
            subagent: None,
            parent_scheduler_handle: None,
            skills: vec![],
            state_path: session_dir.join(".state").join("tool_state.json"),
            memory_backend: None,
            web_search_config: Default::default(),
            web_fetch_config: Default::default(),
            lsp: None,
            image_gen_config: Default::default(),
            video_gen_config: Default::default(),
            app_builder_deployer_config: Default::default(),
            api_key_provider: None,
            attribution_callback: None,
            system_reminder_tag: xai_grok_tools::reminders::DEFAULT_REMINDER_TAG,
        },
    )
    .await
    .map_err(|e| anyhow::anyhow!("failed initializing Prong 17-tool bridge: {e}"))?;
    let defs = bridge.tool_definitions().await;
    Ok(tool_definitions_to_responses_schemas(&defs))
}

/// Neutralize role headers and line separators inside transcript text projected into
/// Auto-review's classifier prompt (mirrors `--grok`'s `neutralize_transcript_user_text`).
fn neutralize_classifier_text(s: &str) -> String {
    const ROLE_NEEDLES: [&str; 5] = ["user:", "assistant:", "system:", "tool:", "developer:"];
    let lower = s.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if let Some(needle) = ROLE_NEEDLES.iter().find(|n| {
            lower_bytes
                .get(i..)
                .is_some_and(|t| t.starts_with(n.as_bytes()))
        }) {
            let colon = i + needle.len() - 1;
            if let Some(label) = s.get(i..colon) {
                out.push_str(label);
            }
            out.push(' ');
            out.push(':');
            i = colon + 1;
            continue;
        }
        let Some(ch) = s.get(i..).and_then(|t| t.chars().next()) else {
            break;
        };
        let mapped = if matches!(
            ch,
            '\r' | '\n' | '\u{0085}' | '\u{000B}' | '\u{000C}' | '\u{2028}' | '\u{2029}'
        ) {
            ' '
        } else {
            ch
        };
        out.push(mapped);
        i += ch.len_utf8();
    }
    out
}

fn cap_classifier_field_with_limit(s: &str, max_bytes: usize) -> String {
    let clean = neutralize_classifier_text(s);
    xai_grok_tools::util::truncate_str_with_marker(&clean, max_bytes).into_owned()
}

fn cap_classifier_field(s: &str) -> String {
    cap_classifier_field_with_limit(s, CLASSIFIER_TURN_MAX_LEN)
}

/// If `trimmed` is a compaction summary item (either FreeHand `<summary>` or legacy Prong
/// continuation format), strip the boilerplate envelope and return `Some(body)`.
fn strip_compaction_summary_envelope(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix(FREEHAND_COMPACTION_PREFIX) {
        let body = rest.strip_suffix(FREEHAND_COMPACTION_SUFFIX).unwrap_or(rest);
        return Some(body.trim());
    }
    if let Some(rest) = trimmed.strip_prefix(LEGACY_COMPACTION_PREFIX) {
        return Some(rest.trim());
    }
    None
}

fn has_leading_compaction_summary(items: &[Value]) -> bool {
    let Some(first) = items.first() else {
        return false;
    };
    if first.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let text = extract_item_text(first);
    strip_compaction_summary_envelope(text.trim()).is_some()
}

/// Project `transcript.json` items into Auto-review [`ClassifierTurn`] entries:
/// - Retains **all** real user prompts (capped at [`CLASSIFIER_USER_TURN_MAX_LEN`] so multi-sentence
///   CJK/Unicode prompts keep dev-host IPs and explicit user authorizations).
/// - When `items` has been compacted, strips the boilerplate `<summary>` envelope and retains up
///   to [`CLASSIFIER_SUMMARY_TURN_MAX_LEN`] bytes of the summary, and prepends any verbatim
///   `persisted_user_messages` (from `messages.json`) that were compacted out of `transcript.json`.
/// - Bounds `AssistantToolUse` history to the most recent [`MAX_CLASSIFIER_TOOL_TURNS`] calls in
///   chronological order (capped at [`CLASSIFIER_TURN_MAX_LEN`]).
/// - Filters `[harness]` and `<system-reminder>`, neutralizing role headers and newlines.
pub fn project_prong_classifier_turns(items: &[Value]) -> Vec<ClassifierTurn> {
    project_prong_classifier_turns_with_history(items, &[])
}

pub fn project_prong_classifier_turns_with_history(
    items: &[Value],
    persisted_user_messages: &[String],
) -> Vec<ClassifierTurn> {
    let mut raw: Vec<ClassifierTurn> = Vec::new();
    let mut total_tool_turns: usize = 0;

    // Collect verbatim non-summary user texts currently present in `items` so we never duplicate
    // recent prompts when restoring earlier verbatim prompts from `messages.json`.
    let mut present_user_texts: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    if !persisted_user_messages.is_empty() && has_leading_compaction_summary(items) {
        for item in items {
            if item.get("role").and_then(Value::as_str) == Some("user") {
                let text = extract_item_text(item);
                let trimmed = text.trim();
                if !trimmed.is_empty()
                    && !trimmed.starts_with("[harness]")
                    && !trimmed.starts_with("<system-reminder>")
                    && !trimmed.starts_with("<monitor-event")
                    && strip_compaction_summary_envelope(trimmed).is_none()
                {
                    present_user_texts.insert(trimmed.to_owned());
                }
            }
        }
        let candidates: Vec<&str> = persisted_user_messages
            .iter()
            .map(|m| m.trim())
            .filter(|trimmed| {
                !trimmed.is_empty()
                    && !trimmed.starts_with("[harness]")
                    && !trimmed.starts_with("<system-reminder>")
                    && !trimmed.starts_with("<monitor-event")
                    && !present_user_texts.contains(*trimmed)
            })
            .collect();

        // Keep the first 2 (original task, dev-host IP, explicit boundaries) plus the most recent 6
        // compacted user prompts, capped at MAX_RESTORED_USER_BYTES total.
        let selected: Vec<&str> = if candidates.len()
            <= RESTORE_FIRST_USER_PROMPTS + RESTORE_RECENT_USER_PROMPTS
        {
            candidates
        } else {
            let mut out = Vec::with_capacity(
                RESTORE_FIRST_USER_PROMPTS + RESTORE_RECENT_USER_PROMPTS,
            );
            out.extend_from_slice(&candidates[..RESTORE_FIRST_USER_PROMPTS]);
            let tail_start = candidates.len() - RESTORE_RECENT_USER_PROMPTS;
            out.extend_from_slice(&candidates[tail_start..]);
            out
        };

        let mut restored_bytes = 0usize;
        for trimmed in selected {
            let capped = cap_classifier_field_with_limit(trimmed, CLASSIFIER_USER_TURN_MAX_LEN);
            if restored_bytes + capped.len() > MAX_RESTORED_USER_BYTES && restored_bytes > 0 {
                break;
            }
            restored_bytes += capped.len();
            raw.push(ClassifierTurn::UserText(capped));
        }
    }

    for item in items {
        let role = item.get("role").and_then(Value::as_str);
        let kind = item.get("type").and_then(Value::as_str);
        if role == Some("user") {
            let text = extract_item_text(item);
            let trimmed = text.trim();
            if !trimmed.is_empty()
                && !trimmed.starts_with("[harness]")
                && !trimmed.starts_with("<system-reminder>")
                && !trimmed.starts_with("<monitor-event")
            {
                if let Some(summary_body) = strip_compaction_summary_envelope(trimmed) {
                    if !summary_body.is_empty() {
                        raw.push(ClassifierTurn::UserText(cap_classifier_field_with_limit(
                            summary_body,
                            CLASSIFIER_SUMMARY_TURN_MAX_LEN,
                        )));
                    }
                } else {
                    raw.push(ClassifierTurn::UserText(cap_classifier_field_with_limit(
                        trimmed,
                        CLASSIFIER_USER_TURN_MAX_LEN,
                    )));
                }
            }
        } else if kind == Some("function_call") {
            let tool = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let args = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            raw.push(ClassifierTurn::AssistantToolUse {
                tool: cap_classifier_field(tool),
                args: cap_classifier_field(args),
            });
            total_tool_turns += 1;
        }
    }
    let mut skip_tools = total_tool_turns.saturating_sub(MAX_CLASSIFIER_TOOL_TURNS);
    if skip_tools == 0 {
        return raw;
    }
    let mut turns = Vec::with_capacity(raw.len() - skip_tools);
    for turn in raw {
        if matches!(turn, ClassifierTurn::AssistantToolUse { .. }) && skip_tools > 0 {
            skip_tools -= 1;
            continue;
        }
        turns.push(turn);
    }
    turns
}

impl ProngToolkit {
    pub(crate) async fn new(opts: ProngToolkitOptions) -> Result<Self> {
        let endpoint = Arc::new(RwLock::new(opts.endpoint.clone()));

        // 1. Permission manager (full Grok security review + Auto-review LLM classifier)
        let owns_permissions = opts.inherited_permissions.is_none();
        let is_subagent = opts.subagent_depth > 0 || opts.inherited_permissions.is_some();
        let permissions = match opts.inherited_permissions {
            Some(existing) => existing,
            None => {
                spawn_prong_permissions(
                    &opts.session_id,
                    &opts.cwd,
                    opts.gateway.clone(),
                    opts.interactive,
                    opts.yolo_mode,
                    opts.permission_mode_hint.as_deref(),
                    opts.cli_permission_rules,
                    endpoint.clone(),
                )
                .await
            }
        };

        // 1b. Discover project AGENTS.md & `.prong/rules/*.md` instructions and inject them
        // into both the model's system prompt and Auto-review's `project_instructions` slot.
        let project_instructions = discover_prong_agents_md(&opts.cwd).await;
        if owns_permissions
            && let Some(ref section) = project_instructions
        {
            let body = strip_system_reminder_tags(section);
            if !body.is_empty() {
                permissions.set_project_instructions(Some(body));
            }
        }

        // 2. Notification stream (forwards live bash chunks, backgrounded-task UI updates,
        // and completed-task auto-wake triggers to Minimal TUI & the parent session wake loop).
        let (notif_tx, mut notif_rx) = mpsc::unbounded_channel::<ToolNotification>();
        let notification_handle = ToolNotificationHandle::new(notif_tx);
        let mid_turn_monitor_queue: Arc<
            parking_lot::Mutex<std::collections::VecDeque<PendingMonitorEvent>>,
        > = Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::new()));
        {
            let gw_opt = opts.gateway.clone();
            let sid = opts.session_id.clone();
            let wake_tx = opts.wake_tx.clone();
            let monitor_queue = Arc::clone(&mid_turn_monitor_queue);
            tokio::task::spawn_local(async move {
                while let Some(notif) = notif_rx.recv().await {
                    match notif {
                        ToolNotification::BashOutputChunk(chunk) => {
                            let Some(ref gw) = gw_opt else { continue };
                            let text = chunk.base.output_lossy();
                            if !text.is_empty() {
                                let update = acp::ToolCallUpdate::new(
                                    acp::ToolCallId::new(chunk.base.tool_call_id),
                                    acp::ToolCallUpdateFields::new()
                                        .status(acp::ToolCallStatus::InProgress)
                                        .content(vec![acp::ToolCallContent::from(
                                            acp::ContentBlock::Text(acp::TextContent::new(text)),
                                        )]),
                                );
                                let _ = gw
                                    .session_notification(acp::SessionNotification::new(
                                        sid.clone(),
                                        acp::SessionUpdate::ToolCallUpdate(update),
                                    ))
                                    .await;
                            }
                        }
                        ToolNotification::BashExecutionBackgrounded(bg) => {
                            if let Some(ref gw) = gw_opt {
                                let notif = crate::extensions::notification::SessionNotification {
                                    session_id: sid.clone(),
                                    update: crate::extensions::notification::SessionUpdate::TaskBackgrounded {
                                        tool_call_id: bg.base.tool_call_id.clone(),
                                        task_id: bg.task_id.clone(),
                                        command: bg.base.command.clone(),
                                        cwd: bg.base.cwd.to_string_lossy().to_string(),
                                        output_file: bg.output_file.to_string_lossy().to_string(),
                                        monitor_description: bg.monitor_description.clone(),
                                        description: bg.description.clone(),
                                    },
                                    meta: None,
                                };
                                if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
                                    let ext = acp::ExtNotification::new(
                                        "x.ai/task_backgrounded",
                                        raw.into(),
                                    );
                                    let _ = gw.ext_notification(ext).await;
                                }
                            }
                        }
                        ToolNotification::TaskCompleted(task_snapshot) => {
                            let is_monitor = task_snapshot.kind
                                == xai_grok_tools::computer::types::TaskKind::Monitor;
                            let task_id = task_snapshot.task_id.clone();
                            let will_wake = if task_snapshot.is_auto_wake_suppressed() {
                                false
                            } else if let Some(ref tx) = wake_tx {
                                let body = if is_monitor {
                                    xai_grok_tools::reminders::task_completion::format_monitor_completion(
                                        &task_snapshot,
                                        Some("get_terminal_command_output"),
                                    )
                                } else {
                                    xai_grok_tools::reminders::task_completion::format_bash_completion(
                                        &task_snapshot,
                                        Some("get_terminal_command_output"),
                                        Some("read_file"),
                                    )
                                };
                                let message = xai_grok_tools::reminders::wrap_reminder(&body);
                                tx.send(BackgroundWakeEvent {
                                    prompt_id: format!("task-completed-{task_id}"),
                                    message,
                                    task_id: Some(task_id.clone()),
                                    enqueued_at: Instant::now(),
                                    delivered: None,
                                })
                                .is_ok()
                            } else {
                                false
                            };
                            if let Some(ref gw) = gw_opt {
                                let mut notification =
                                    crate::extensions::notification::SessionNotification {
                                        session_id: sid.clone(),
                                        update: crate::extensions::notification::SessionUpdate::TaskCompleted {
                                            task_snapshot,
                                            will_wake,
                                        },
                                        meta: None,
                                    };
                                if let Some(params) =
                                    crate::tools::task_completed_frame::encode(&mut notification)
                                {
                                    let ext = acp::ExtNotification::new(
                                        crate::tools::task_completed_frame::METHOD,
                                        params.into_inner().into(),
                                    );
                                    let _ = gw.ext_notification(ext).await;
                                }
                            }
                        }
                        ToolNotification::MonitorEvent(event) => {
                            if let Some(owner) = event.owner_session_id.as_deref()
                                && owner != sid.0.as_ref()
                            {
                                continue;
                            }
                            if let Some(ref gw) = gw_opt {
                                let notif = crate::extensions::notification::SessionNotification {
                                    session_id: sid.clone(),
                                    update: crate::extensions::notification::SessionUpdate::MonitorEvent {
                                        task_id: event.task_id.clone(),
                                        description: event.description.clone(),
                                        event_text: event.raw_text.clone(),
                                    },
                                    meta: None,
                                };
                                if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
                                    let ext = acp::ExtNotification::new(
                                        "x.ai/monitor_event",
                                        raw.into(),
                                    );
                                    let _ = gw.ext_notification(ext).await;
                                }
                            }
                            let delivered = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            {
                                let mut q = monitor_queue.lock();
                                while q
                                    .front()
                                    .is_some_and(|e| e.delivered.load(std::sync::atomic::Ordering::Acquire))
                                {
                                    q.pop_front();
                                }
                                while q.len() >= MAX_PENDING_MID_TURN_MONITOR_EVENTS {
                                    q.pop_front();
                                }
                                q.push_back(PendingMonitorEvent {
                                    message: event.event_text.clone(),
                                    delivered: Arc::clone(&delivered),
                                });
                            }
                            if let Some(ref tx) = wake_tx {
                                let _ = tx.send(BackgroundWakeEvent {
                                    prompt_id: format!("notifications-{}", uuid::Uuid::now_v7()),
                                    message: event.event_text,
                                    task_id: None,
                                    enqueued_at: Instant::now(),
                                    delivered: Some(delivered),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            });
        }

        // 3. Subagent coordinator (wires `task`, `send_subagent_message`, `get_task_output`, `kill_task`, `wait_tasks`)
        let (sub_sender, sub_rx) = SubagentCoordinator::<ProngChildRunner>::channel();
        let sub_event_tx = sub_sender.event_sender();
        let runner = ProngChildRunner {
            parent_session_id: opts.session_id.clone(),
            parent_session_dir: opts.session_dir.clone(),
            gateway: opts.gateway.clone(),
            wake_tx: opts.wake_tx.clone(),
            cwd: opts.cwd.clone(),
            endpoint: endpoint.clone(),
            permissions: permissions.clone(),
            parent_depth: opts.subagent_depth,
        };
        let coord_cfg = CoordinatorConfig::default();
        tokio::task::spawn_local(
            SubagentCoordinator::from_channel(sub_rx, runner, coord_cfg).run(),
        );
        let subagent_resources = SubagentSessionResources {
            backend: SubagentBackendResource(Arc::new(ChannelBackend::for_coordinator_session(
                sub_sender,
                opts.session_id.0.to_string(),
            ))),
            event_sender: sub_event_tx,
            depth: SubagentDepthCounter(opts.subagent_depth),
            session_id: SessionIdResource(opts.session_id.0.to_string()),
        };

        // 4. Finalize ToolBridge with all pure-local Grok tools (omitting `ask_user_question` on subagents, matching `--grok`)
        let terminal_backend = Arc::new(LocalTerminalBackend::new_local(Default::default()));
        let state_path = opts.session_dir.join(".state").join("tool_state.json");
        let bridge = ToolBridge::finalize_builder(
            ToolBridge::get_builder(),
            build_tool_server_config_for_session(is_subagent),
            SessionContext {
                backend: terminal_backend,
                fs: Arc::new(LocalFs),
                cwd: opts.cwd.clone(),
                session_folder: opts.session_dir.clone(),
                session_env: Arc::new(HashMap::new()),
                notification_handle,
                owner_session_id: Some(opts.session_id.0.to_string()),
                subagent: Some(subagent_resources),
                parent_scheduler_handle: None,
                skills: vec![],
                state_path,
                memory_backend: None,
                web_search_config: Default::default(),
                web_fetch_config: Default::default(),
                lsp: None,
                image_gen_config: Default::default(),
                video_gen_config: Default::default(),
                app_builder_deployer_config: Default::default(),
                api_key_provider: None,
                attribution_callback: None,
                system_reminder_tag: xai_grok_tools::reminders::DEFAULT_REMINDER_TAG,
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("failed initializing Prong 17-tool bridge: {e}"))?;

        // 5b. Wire `update_goal` tool handler backed by `<session_dir>/.state/goal.json`
        {
            let (goal_tx, mut goal_rx) = mpsc::unbounded_channel::<UpdateGoalEnvelope>();
            bridge.update_resource(GoalUpdateHandle(goal_tx)).await;
            let goal_session_dir = opts.session_dir.clone();
            tokio::task::spawn_local(async move {
                while let Some((input, ack_tx)) = goal_rx.recv().await {
                    let ack = handle_goal_tool_update(&goal_session_dir, input);
                    let _ = ack_tx.send(ack);
                }
            });
        }

        // 5. Wire interactive `ask_user_question` reverse-RPC over ACP for root sessions only
        if !is_subagent && let Some(gw) = opts.gateway.clone() {
            let (q_tx, mut q_rx) = mpsc::unbounded_channel::<UserQuestionRequest>();
            bridge.update_resource(UserQuestionSender(q_tx)).await;
            let sid = opts.session_id.clone();
            tokio::task::spawn_local(async move {
                while let Some(mut request) = q_rx.recv().await {
                    let ext_req = AskUserQuestionExtRequest {
                        session_id: sid.0.to_string(),
                        tool_call_id: request.tool_call_id.clone(),
                        questions: request.questions.clone(),
                        mode: AskUserQuestionMode::Default,
                    };
                    let raw = match serde_json::value::to_raw_value(&ext_req) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = request
                                .result_tx
                                .send(Err(UserQuestionError::MalformedResponse(e.to_string())));
                            continue;
                        }
                    };
                    let acp_req = acp::ExtRequest::new("x.ai/ask_user_question", raw.into());
                    let questions_for_resp = request.questions.clone();
                    let resp = tokio::select! {
                        biased;
                        () = request.result_tx.closed() => Ok(UserQuestionResponse::Cancelled),
                        res = gw.ext_method(acp_req) => match res {
                            Ok(raw_resp) => {
                                match serde_json::from_str::<AskUserQuestionExtResponse>(raw_resp.0.get()) {
                                    Ok(typed) => Ok(typed.into_response(questions_for_resp)),
                                    Err(e) => Err(UserQuestionError::MalformedResponse(e.to_string())),
                                }
                            }
                            Err(_) => Ok(UserQuestionResponse::Cancelled),
                        }
                    };
                    let _ = request.result_tx.send(resp);
                }
            });
        }

        let defs = bridge.tool_definitions().await;
        let cached_schemas = tool_definitions_to_responses_schemas(&defs);

        Ok(Self {
            session_id: opts.session_id,
            cwd: opts.cwd,
            session_dir: opts.session_dir,
            gateway: opts.gateway,
            bridge,
            permissions,
            endpoint,
            cached_schemas,
            project_instructions,
            live_stats: None,
            mid_turn_monitor_queue,
            is_subagent,
        })
    }

    /// Drain any undelivered `<monitor-event>` notifications so they are injected between
    /// tool rounds of an active turn (matching `--grok`'s `NotificationPriority::Next`).
    /// Each returned event is atomically marked delivered so `spawn_wake_loop` will skip it.
    pub(crate) fn drain_mid_turn_monitor_events(&self) -> Vec<String> {
        let mut q = self.mid_turn_monitor_queue.lock();
        let mut out = Vec::new();
        while let Some(ev) = q.pop_front() {
            if !ev.delivered.swap(true, std::sync::atomic::Ordering::AcqRel) {
                out.push(ev.message);
            }
        }
        out
    }

    /// Formatted `AGENTS.md` / `.prong/rules/*.md` project instructions section, if any.
    pub(crate) fn project_instructions(&self) -> Option<&str> {
        self.project_instructions.as_deref()
    }

    fn set_live_stats(&mut self, stats: Arc<parking_lot::Mutex<ChildLiveStats>>) {
        self.live_stats = Some(stats);
    }

    /// Update the shared endpoint configuration (called after `/model` or `/effort` changes).
    pub(crate) async fn sync_endpoint(&self, new_ep: FreehandEndpointConfig) {
        *self.endpoint.write().await = new_ep;
    }

    /// Check whether a background task/subagent completion has already been reported/consumed
    /// (e.g., via `get_task_output` or `wait_tasks`) in the shared `ReportedTaskCompletions` state.
    pub(crate) async fn is_task_completion_reported(&self, task_id: &str) -> bool {
        use xai_grok_tools::reminders::task_completion::ReportedTaskCompletions;
        use xai_grok_tools::types::resources::State;
        let resources = self.bridge.shared_resources().await;
        let res = resources.lock().await;
        res.get::<State<ReportedTaskCompletions>>()
            .is_some_and(|reported| reported.is_reported(task_id))
    }

    /// Mark a background task/subagent completion as reported so duplicate wakes/reminders cannot fire.
    pub(crate) async fn mark_task_completion_reported(&self, task_id: &str) {
        use xai_grok_tools::reminders::task_completion::ReportedTaskCompletions;
        use xai_grok_tools::types::resources::State;
        let resources = self.bridge.shared_resources().await;
        let mut res = resources.lock().await;
        res.get_or_default::<State<ReportedTaskCompletions>>()
            .mark_reported(task_id);
    }

    /// OpenAI Responses API function schemas for all 17 tools.
    pub(crate) fn responses_tool_schemas(&self) -> Vec<Value> {
        self.cached_schemas.clone()
    }

    /// Refresh the Auto-review classifier's transcript from `transcript.json` items, matching `--grok`.
    /// No-op on child subagents so a subagent's synthetic task prompt never clobbers the root
    /// session's authentic first-party user requests on the shared `PermissionHandle`.
    pub(crate) fn update_classifier_transcript(&self, items: &[Value]) {
        if self.is_subagent {
            return;
        }
        let persisted_user_msgs: Vec<String> = if has_leading_compaction_summary(items) {
            crate::freehand::store::read_messages(&self.session_dir)
                .into_iter()
                .filter_map(|m| m.text)
                .collect()
        } else {
            Vec::new()
        };
        self.permissions
            .set_classifier_transcript(project_prong_classifier_turns_with_history(
                items,
                &persisted_user_msgs,
            ));
    }

    /// Parse, security-review, execute, and emit ACP UI updates for one tool call.
    pub(crate) async fn execute_tool_call(
        &self,
        call_id: &str,
        name: &str,
        args_raw: &str,
        cancel: &CancellationToken,
    ) -> ToolExecOutcome {
        let args_val: Value = match serde_json::from_str(args_raw) {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("Invalid JSON arguments for tool '{name}': {e}");
                return ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 1,
                    denied: false,
                    permission_event: None,
                };
            }
        };

        let tool_input = match self.bridge.try_parse(name, args_val.clone()).await {
            Ok(parsed) => parsed,
            Err(e) => {
                let msg = format!("Invalid parameters for tool '{name}': {e}");
                return ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 1,
                    denied: false,
                    permission_event: None,
                };
            }
        };

        let access_kind = AccessKind::from(&tool_input);
        let title = format_tool_title(name, &args_val);
        let acp_kind = map_acp_tool_kind(self.bridge.tool_kind(name));

        // Notify TUI that the tool call started (pending permission review)
        if let Some(gw) = &self.gateway {
            let tc = acp::ToolCall::new(acp::ToolCallId::new(call_id), title.clone())
                .kind(acp_kind)
                .status(acp::ToolCallStatus::Pending)
                .raw_input(args_val.clone());
            let _ = gw
                .session_notification(acp::SessionNotification::new(
                    self.session_id.clone(),
                    acp::SessionUpdate::ToolCall(tc),
                ))
                .await;
        }

        // Security review via Grok's PermissionHandle (policy + GatePreflight + Auto-review + AcpPrompter)
        let perm_update = acp::ToolCallUpdate::new(
            acp::ToolCallId::new(call_id),
            acp::ToolCallUpdateFields::new()
                .title(title.clone())
                .kind(acp_kind)
                .raw_input(args_val.clone()),
        );
        let path_context = Some(RequestPathContext {
            real_cwd: self.cwd.clone(),
            display_cwd: None,
        });
        let resolution = self
            .permissions
            .request(PermissionRequest {
                path_context,
                session_id: Some(self.session_id.0.to_string()),
                ..PermissionRequest::new(access_kind, perm_update)
            })
            .await;

        let permission_event = resolution.event;
        match resolution.decision {
            Decision::Allow | Decision::Ask => {}
            Decision::PolicyDeny(reason) => {
                let msg = format!("Tool '{name}' blocked by permission policy: {reason}");
                self.emit_failed_update(call_id, &msg).await;
                return ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 1,
                    denied: true,
                    permission_event,
                };
            }
            Decision::Reject(reason) => {
                let msg = if reason.trim().is_empty() {
                    format!("Tool '{name}' was rejected by security review / user.")
                } else {
                    format!("Tool '{name}' rejected: {reason}")
                };
                self.emit_failed_update(call_id, &msg).await;
                return ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 1,
                    denied: true,
                    permission_event,
                };
            }
            Decision::FollowupMessage(msg) => {
                let text = format!("User interrupted tool '{name}' with follow-up: {msg}");
                self.emit_failed_update(call_id, &text).await;
                return ToolExecOutcome {
                    preview: text.clone(),
                    output_text: text,
                    exit_code: 1,
                    denied: true,
                    permission_event,
                };
            }
            Decision::Cancelled => {
                let msg = format!("Tool '{name}' cancelled.");
                self.emit_failed_update(call_id, &msg).await;
                return ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 130,
                    denied: true,
                    permission_event,
                };
            }
        }

        // Mark in-progress before executing
        if let Some(ref stats) = self.live_stats {
            let mut s = stats.lock();
            s.tool_calls = s.tool_calls.saturating_add(1);
            if !s.tools_used.iter().any(|t| t == name) {
                s.tools_used.push(name.to_string());
            }
        }
        if let Some(gw) = &self.gateway {
            let update = acp::ToolCallUpdate::new(
                acp::ToolCallId::new(call_id),
                acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress),
            );
            let _ = gw
                .session_notification(acp::SessionNotification::new(
                    self.session_id.clone(),
                    acp::SessionUpdate::ToolCallUpdate(update),
                ))
                .await;
        }

        // Execute through ToolBridge (with cooperative cancel)
        let call_fut = self.bridge.call(name, args_val, call_id);
        let run_res = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let msg = format!("[harness] tool '{name}' cancelled by user");
                self.emit_failed_update(call_id, &msg).await;
                return ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 130,
                    denied: false,
                    permission_event,
                };
            }
            res = call_fut => res,
        };

        match run_res {
            Ok(tool_res) => {
                // Emit rich ACP ToolCallUpdate (+ Plan update for todo_write)
                if let Some(gw) = &self.gateway {
                    if let Some(plan) = acp_plan_update(&tool_res.output) {
                        let _ = gw
                            .session_notification(acp::SessionNotification::new(
                                self.session_id.clone(),
                                acp::SessionUpdate::Plan(plan),
                            ))
                            .await;
                    }
                    if let Some(update) = acp_tool_update(&tool_res.output, call_id, None, None) {
                        let _ = gw
                            .session_notification(acp::SessionNotification::new(
                                self.session_id.clone(),
                                acp::SessionUpdate::ToolCallUpdate(update),
                            ))
                            .await;
                    } else {
                        let preview_text = truncate_utf8(&tool_res.prompt_text, 4096);
                        let update = acp::ToolCallUpdate::new(
                            acp::ToolCallId::new(call_id),
                            acp::ToolCallUpdateFields::new()
                                .status(acp::ToolCallStatus::Completed)
                                .content(vec![acp::ToolCallContent::from(
                                    acp::ContentBlock::Text(acp::TextContent::new(preview_text)),
                                )]),
                        );
                        let _ = gw
                            .session_notification(acp::SessionNotification::new(
                                self.session_id.clone(),
                                acp::SessionUpdate::ToolCallUpdate(update),
                            ))
                            .await;
                    }
                }
                let exit_code = tool_output_exit_code(&tool_res.output);
                let output_text = truncate_utf8(&tool_res.prompt_text, MAX_TOOL_RESULT_BYTES);
                let preview = output_text.lines().take(8).collect::<Vec<_>>().join("\n");
                ToolExecOutcome {
                    output_text,
                    exit_code,
                    preview,
                    denied: false,
                    permission_event,
                }
            }
            Err(err) => {
                let msg = format!("Tool '{name}' failed: {err}");
                self.emit_failed_update(call_id, &msg).await;
                ToolExecOutcome {
                    preview: msg.clone(),
                    output_text: msg,
                    exit_code: 1,
                    denied: false,
                    permission_event,
                }
            }
        }
    }

    async fn emit_failed_update(&self, call_id: &str, msg: &str) {
        if let Some(gw) = &self.gateway {
            let update = acp::ToolCallUpdate::new(
                acp::ToolCallId::new(call_id),
                acp::ToolCallUpdateFields::new()
                    .status(acp::ToolCallStatus::Failed)
                    .content(vec![acp::ToolCallContent::from(acp::ContentBlock::Text(
                        acp::TextContent::new(msg.to_string()),
                    ))]),
            );
            let _ = gw
                .session_notification(acp::SessionNotification::new(
                    self.session_id.clone(),
                    acp::SessionUpdate::ToolCallUpdate(update),
                ))
                .await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_prong_permissions(
    session_id: &acp::SessionId,
    cwd: &PathBuf,
    gateway: Option<GatewaySender>,
    interactive: bool,
    yolo_mode: bool,
    permission_mode_hint: Option<&str>,
    cli_permission_rules: Vec<PermissionRule>,
    endpoint: Arc<RwLock<FreehandEndpointConfig>>,
) -> PermissionHandle {
    let project_trusted = crate::agent::folder_trust::project_scope_allowed(cwd.as_path());
    let yolo_lock = permission_resolution::yolo_policy_lock();
    let yolo_pin = yolo_lock.as_ref().map(|lock| lock.reason.message());
    let mut permission_config = permission_resolution::resolve_permission_config_with_fallback_pinned(
        cwd.as_path(),
        project_trusted,
        yolo_lock.as_ref(),
    )
    .await;

    if !cli_permission_rules.is_empty() {
        match &mut permission_config {
            Some(cfg) => {
                let mut merged = cli_permission_rules;
                merged.append(&mut cfg.rules);
                cfg.rules = merged;
            }
            None => {
                permission_config = Some(PermissionConfig::new(cli_permission_rules));
            }
        }
    }
    permission_resolution::apply_permission_mode_hint(
        &mut permission_config,
        permission_mode_hint,
        yolo_pin,
    );
    let deny_read_globs = permission_config
        .as_ref()
        .map(permission_resolution::deny_read_globs_from_config)
        .unwrap_or_default();

    let client_type = if interactive {
        ClientType::GrokPager
    } else {
        ClientType::Generic
    };

    let Some(gw) = gateway else {
        return PermissionHandle::allow_all();
    };
    let abs_cwd = xai_grok_paths::AbsPathBuf::new(cwd.clone())
        .or_else(|_| {
            let cur = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            xai_grok_paths::AbsPathBuf::new(cur.join(cwd))
        })
        .unwrap_or_else(|_| xai_grok_paths::AbsPathBuf::new(PathBuf::from("/")).expect("root abs"));

    let (permissions, _events_rx) = spawn_permission_manager_with_pin(
        session_id.clone(),
        gw,
        abs_cwd,
        client_type,
        permission_config,
        deny_read_globs,
        vec![],
        yolo_mode,
        None,
        crate::util::config::remember_tool_approvals_from_disk(),
        yolo_pin,
    );

    if !yolo_mode {
        permissions.set_auto_mode(true);
        wire_responses_auto_classifier(session_id, &permissions, endpoint);
    }

    permissions
}

/// Wire Grok's Auto-review LLM classifier onto the active OpenAI Responses API endpoint.
fn wire_responses_auto_classifier(
    session_id: &acp::SessionId,
    permissions: &PermissionHandle,
    endpoint: Arc<RwLock<FreehandEndpointConfig>>,
) {
    let auto_cfg = crate::util::config::resolve_auto_mode_config_from_disk();
    permissions.set_auto_deny_instead_of_prompt(auto_cfg.deny_instead_of_prompt.unwrap_or(false));
    let (prompt_type, classifier_effort) =
        crate::util::config::auto_mode_classifier_defaults(&auto_cfg, true);
    let classifier_effort_str: Option<String> =
        classifier_effort.map(|e| <&'static str>::from(e).to_string());
    let classify_timeout = crate::util::config::auto_mode_classify_timeout(&auto_cfg);
    let cache_key = format!("prong-classifier-{}", session_id.0);

    let (tx, mut rx) = mpsc::unbounded_channel::<(
        Vec<ClassifierMessage>,
        tokio::sync::oneshot::Sender<
            Result<String, xai_grok_workspace::permission::ClassifierFailure>,
        >,
    )>();

    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(classify_timeout)
        .tcp_nodelay(true)
        .http2_keep_alive_interval(std::time::Duration::from_secs(15))
        .http2_keep_alive_timeout(std::time::Duration::from_secs(5))
        .http2_keep_alive_while_idle(true)
        .build()
        .unwrap_or_default();

    tokio::task::spawn_local(async move {
        let json_schema = xai_grok_workspace::permission::classifier_output_json_schema();
        let mut hints = ClassifierQueryHints::default();
        let mut hints_target: Option<(String, String)> = None;
        while let Some((messages, respond_to)) = rx.recv().await {
            let ep = endpoint.read().await.clone();
            let target = (ep.base_url.clone(), ep.model.clone());
            if hints_target.as_ref() != Some(&target) {
                hints = ClassifierQueryHints::default();
                hints_target = Some(target);
            }
            let fut = call_responses_classifier_query(
                &http,
                &ep,
                &messages,
                &json_schema,
                classifier_effort_str.as_deref(),
                Some(cache_key.as_str()),
                &mut hints,
            );
            let res = match tokio::time::timeout(classify_timeout, fut).await {
                Ok(Ok(text)) => Ok(text),
                Ok(Err(e)) => {
                    tracing::warn!(
                        model = %ep.model,
                        error = %e,
                        "prong auto-mode classifier side-query failed"
                    );
                    Err(
                        xai_grok_workspace::permission::ClassifierFailure::TransportError(
                            e.to_string(),
                        ),
                    )
                }
                Err(_) => {
                    tracing::warn!(
                        model = %ep.model,
                        timeout_ms = classify_timeout.as_millis() as u64,
                        "prong auto-mode classifier side-query timed out"
                    );
                    Err(xai_grok_workspace::permission::ClassifierFailure::Timeout)
                }
            };
            let _ = respond_to.send(res);
        }
    });

    let clf = LlmPermissionClassifier::with_channel(tx, prompt_type);
    permissions.set_classifier_with_side_query(clf, true);
    tracing::info!(
        prompt_type = ?prompt_type,
        reasoning_effort = ?classifier_effort,
        timeout_ms = classify_timeout.as_millis() as u64,
        "Wired live LLM permission auto-mode classifier (Prong Responses side-query)"
    );
}

// ---------------------------------------------------------------------------
// Subagent ChildRunner for Prong default mode (`task` / `send_subagent_message` / `wait_tasks`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ChildInboxState {
    closed: bool,
    messages: Vec<String>,
}

/// Thread-safe active-message inbox shared between [`ProngChildControl`] (coordinator side)
/// and the running child [`FreehandAgent`].
#[derive(Clone, Default)]
pub(crate) struct ChildMessageInbox {
    inner: Arc<parking_lot::Mutex<ChildInboxState>>,
}

impl ChildMessageInbox {
    pub(crate) fn admit(&self, delivery: ActiveAgentMessageDelivery) -> ActiveMessageAdmission {
        let mut state = self.inner.lock();
        if state.closed {
            return ActiveMessageAdmission::ChannelClosed;
        }
        let msg = delivery.message();
        let formatted = format!(
            "<parent_agent_message message_id=\"{}\" sender=\"{}\">\n{}\n</parent_agent_message>",
            msg.message_id, msg.sender_session_id, msg.text
        );
        match delivery.commit_admission(|| {
            state.messages.push(formatted);
        }) {
            Some(()) => ActiveMessageAdmission::Admitted,
            None => ActiveMessageAdmission::Rejected,
        }
    }

    pub(crate) fn drain(&self) -> Vec<String> {
        let mut state = self.inner.lock();
        std::mem::take(&mut state.messages)
    }

    /// Atomically close the inbox if empty; otherwise drain and return the remaining messages
    /// so no admitted message is lost right as the child is finishing its last round.
    pub(crate) fn close_if_empty(&self) -> Option<Vec<String>> {
        let mut state = self.inner.lock();
        if state.messages.is_empty() {
            state.closed = true;
            None
        } else {
            Some(std::mem::take(&mut state.messages))
        }
    }

    pub(crate) fn close(&self) {
        self.inner.lock().closed = true;
    }
}

struct ProngChildControl {
    cancel: CancellationToken,
    inbox: ChildMessageInbox,
    live_stats: Arc<parking_lot::Mutex<ChildLiveStats>>,
}

impl ChildControl for ProngChildControl {
    type ProgressFuture = std::future::Ready<SubagentProgress>;

    fn progress(&self) -> Self::ProgressFuture {
        let s = self.live_stats.lock();
        std::future::ready(SubagentProgress {
            tool_call_count: s.tool_calls,
            ..SubagentProgress::default()
        })
    }

    fn send_active_message(
        &self,
        delivery: ActiveAgentMessageDelivery,
    ) -> SendBoxFuture<ActiveMessageAdmission> {
        let admission = self.inbox.admit(delivery);
        Box::pin(std::future::ready(admission))
    }

    fn cancel(&self) {
        self.inbox.close();
        self.cancel.cancel();
    }
}

async fn emit_xai_session_notification(
    gw: &GatewaySender,
    session_id: &acp::SessionId,
    update: crate::extensions::notification::SessionUpdate,
) {
    let notif = crate::extensions::notification::SessionNotification {
        session_id: session_id.clone(),
        update,
        meta: None,
    };
    if let Ok(raw) = serde_json::value::to_raw_value(&notif) {
        let ext = acp::ExtNotification::new("x.ai/session_notification", raw.into());
        let _ = gw.ext_notification(ext).await;
    }
}

struct ProngChildRunner {
    parent_session_id: acp::SessionId,
    parent_session_dir: PathBuf,
    gateway: Option<GatewaySender>,
    wake_tx: Option<mpsc::UnboundedSender<BackgroundWakeEvent>>,
    cwd: PathBuf,
    endpoint: Arc<RwLock<FreehandEndpointConfig>>,
    permissions: PermissionHandle,
    parent_depth: u32,
}

impl ChildRunner for ProngChildRunner {
    type Control = ProngChildControl;
    type RootControl = NoRootControl;
    type CompletionData = ();
    type RunFuture = Pin<Box<dyn std::future::Future<Output = ChildRunOutput<()>>>>;
    type ValidateFuture =
        Pin<Box<dyn std::future::Future<Output = SubagentValidateTypeOutcome>>>;
    type DescribeFuture = Pin<Box<dyn std::future::Future<Output = SubagentDescribeOutcome>>>;

    fn run(&self, req: ChildRunRequest<Self::Control>) -> Self::RunFuture {
        let parent_sid = self.parent_session_id.clone();
        let parent_session_dir = self.parent_session_dir.clone();
        let gateway = self.gateway.clone();
        let default_cwd = self.cwd.clone();
        let endpoint_arc = self.endpoint.clone();
        let permissions = self.permissions.clone();
        let next_depth = self.parent_depth.saturating_add(1);

        Box::pin(async move {
            use crate::extensions::notification::SessionUpdate as XaiUpdate;

            let started = Instant::now();
            let ep = endpoint_arc.read().await.clone();
            let subagent_id = req.request.id.clone();
            let subagent_type = req.request.subagent_type.clone();
            let description = req.request.description.clone();
            let attempt_id = Some(req.attempt_id.to_string());
            let child_sid = subagent_id.clone();
            let cancel = req.cancellation.clone();
            let context_window_tokens = ep.context_window.unwrap_or(0);
            let inbox = ChildMessageInbox::default();
            let live_stats = Arc::new(parking_lot::Mutex::new(ChildLiveStats::default()));
            let is_wake = req.wake_origin.is_some();
            let resume_from = req.request.resume_from.clone();
            let cwd = req
                .request
                .cwd
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir())
                .unwrap_or(default_cwd);

            let finish_failed = |err_msg: String, cancelled: bool, spawned_emitted: bool| {
                let gw = gateway.clone();
                let parent_sid = parent_sid.clone();
                let subagent_id = subagent_id.clone();
                let attempt_id = attempt_id.clone();
                let child_sid = child_sid.clone();
                let subagent_type = subagent_type.clone();
                async move {
                    let duration_ms = started.elapsed().as_millis() as u64;
                    if spawned_emitted && let Some(ref gw) = gw {
                        emit_xai_session_notification(
                            gw,
                            &parent_sid,
                            XaiUpdate::SubagentFinished {
                                subagent_id: subagent_id.clone(),
                                attempt_id,
                                child_session_id: child_sid.clone(),
                                status: if cancelled { "cancelled" } else { "failed" }.to_string(),
                                error: Some(err_msg.clone()),
                                tool_calls: 0,
                                turns: 0,
                                duration_ms,
                                tokens_used: 0,
                                output: None,
                                will_wake: false,
                            },
                        )
                        .await;
                    }
                    ChildRunOutput {
                        result: SubagentResult {
                            success: false,
                            output: Arc::from(""),
                            error: Some(err_msg),
                            cancelled,
                            subagent_id,
                            child_session_id: child_sid,
                            subagent_type,
                            duration_ms,
                            ..Default::default()
                        },
                        completion_data: (),
                        snapshot_ref: None,
                    }
                }
            };

            // Persist subagent sessions under `<parent_session_dir>/subagents/<child_sid>/` so:
            // - completed subagents can be woken in-place via `send_subagent_message` (same ID),
            // - `task(resume_from=...)` can seed a fresh child from the source child's transcript,
            // - deleting the parent session cleans up all its subagents automatically.
            let sub_root = parent_session_dir.join("subagents");
            let (session_dir, effective_resumed_from, created_fresh) = if is_wake {
                let valid_id = match validate_session_id(&child_sid) {
                    Ok(id) => id,
                    Err(err) => {
                        return finish_failed(
                            format!("invalid subagent id for wake: {err}"),
                            false,
                            false,
                        )
                        .await;
                    }
                };
                let existing = sub_root.join(valid_id);
                if !existing.join("session.json").is_file() {
                    return finish_failed(
                        format!(
                            "persisted subagent session '{}' not found for wake",
                            child_sid
                        ),
                        false,
                        false,
                    )
                    .await;
                }
                (existing, Some(child_sid.clone()), false)
            } else {
                let seed_items = if let Some(ref src_id) = resume_from {
                    let valid_src = match validate_session_id(src_id) {
                        Ok(id) => id,
                        Err(err) => {
                            return finish_failed(
                                format!("invalid resume_from subagent id: {err}"),
                                false,
                                false,
                            )
                            .await;
                        }
                    };
                    let src_dir = sub_root.join(valid_src);
                    if !src_dir.join("transcript.json").is_file() {
                        return finish_failed(
                            format!("resume_from subagent '{}' not found on disk", src_id),
                            false,
                            false,
                        )
                        .await;
                    }
                    match read_transcript_items(&src_dir) {
                        Ok(items) => Some(items),
                        Err(err) => {
                            return finish_failed(
                                format!("failed reading resume_from transcript '{}': {err}", src_id),
                                false,
                                false,
                            )
                            .await;
                        }
                    }
                } else {
                    None
                };

                let dir = match create_session_for_mode_in(
                    SessionMode::Prong,
                    &sub_root,
                    &cwd,
                    &ep,
                    false,
                    Some(&child_sid),
                ) {
                    Ok(dir) => dir,
                    Err(err) => {
                        return finish_failed(
                            format!("failed creating subagent session: {err}"),
                            false,
                            false,
                        )
                        .await;
                    }
                };
                if let Some(items) = seed_items {
                    let payload = json!({ "items": items });
                    if let Err(err) = atomic_write_json(&dir.join("transcript.json"), &payload)
                        .and_then(|_| {
                            atomic_write_json(
                                &dir.join(".state").join("transcript.last_good.json"),
                                &payload,
                            )
                        })
                    {
                        let _ = std::fs::remove_dir_all(&dir);
                        return finish_failed(
                            format!("failed seeding resumed subagent transcript: {err}"),
                            false,
                            false,
                        )
                        .await;
                    }
                }
                (dir, resume_from.clone(), true)
            };

            let mut child_agent = match FreehandAgent::open_with_mode(
                session_dir.clone(),
                ep.clone(),
                SessionMode::Prong,
            ) {
                Ok(a) => a,
                Err(err) => {
                    if created_fresh {
                        let _ = std::fs::remove_dir_all(&session_dir);
                    }
                    return finish_failed(
                        format!("failed opening subagent session: {err}"),
                        false,
                        false,
                    )
                    .await;
                }
            };

            child_agent.disable_snapshots("subagent");
            let mut toolkit = match ProngToolkit::new(ProngToolkitOptions {
                session_id: acp::SessionId::new(child_sid.clone()),
                cwd: cwd.clone(),
                session_dir: session_dir.clone(),
                endpoint: ep.clone(),
                gateway: gateway.clone(),
                interactive: false,
                yolo_mode: false,
                permission_mode_hint: None,
                cli_permission_rules: vec![],
                inherited_permissions: Some(permissions),
                subagent_depth: next_depth,
                wake_tx: None,
            })
            .await
            {
                Ok(tk) => tk,
                Err(err) => {
                    if created_fresh {
                        let _ = std::fs::remove_dir_all(&session_dir);
                    }
                    return finish_failed(
                        format!("failed initializing subagent toolkit/security review: {err}"),
                        false,
                        false,
                    )
                    .await;
                }
            };
            toolkit.set_live_stats(live_stats.clone());
            child_agent.attach_prong_toolkit(toolkit);
            child_agent.attach_child_inbox(inbox.clone());

            // Report `started` only after the child session and toolkit are open and ready,
            // so waking `send_subagent_message` calls only observe `Message accepted` once
            // the resumed session can actually run (and pre-start errors roll back cleanly).
            let _ = req
                .reporter
                .started(
                    xai_grok_tools::implementations::grok_build::task::coordinator::StartedChild {
                        child_session_id: child_sid.clone(),
                        persona: Some(subagent_type.clone()),
                        resumed_from: effective_resumed_from.clone(),
                        child_cwd: cwd.to_string_lossy().to_string(),
                        worktree_path: None,
                        effective_model_id: ep.model.clone(),
                        definition_background: false,
                        control: ProngChildControl {
                            cancel: cancel.clone(),
                            inbox: inbox.clone(),
                            live_stats: live_stats.clone(),
                        },
                    },
                )
                .await;

            // Emit `SubagentSpawned` so Minimal TUI renders the live subagent card and routes
            // nested child tool updates.
            if let Some(ref gw) = gateway {
                emit_xai_session_notification(
                    gw,
                    &parent_sid,
                    XaiUpdate::SubagentSpawned {
                        subagent_id: subagent_id.clone(),
                        attempt_id: attempt_id.clone(),
                        parent_session_id: parent_sid.0.to_string(),
                        parent_prompt_id: None,
                        child_session_id: child_sid.clone(),
                        subagent_type: subagent_type.clone(),
                        description: description.clone(),
                        effective_context_source: Some(
                            if effective_resumed_from.is_some() {
                                "resumed"
                            } else {
                                "new"
                            }
                            .to_string(),
                        ),
                        context_normalized: false,
                        capability_mode: None,
                        persona: Some(subagent_type.clone()),
                        role: None,
                        model: Some(ep.model.clone()),
                        resumed_from: effective_resumed_from,
                        workflow_run_id: None,
                        agent_address: req.agent_address.as_ref().map(ToString::to_string),
                    },
                )
                .await;
            }

            // Periodic `SubagentProgress` publisher so elapsed time and tool-call counters tick live in Minimal TUI.
            let progress_stop = CancellationToken::new();
            let progress_task = gateway.clone().map(|gw| {
                let stop = progress_stop.clone();
                let parent_sid = parent_sid.clone();
                let subagent_id = subagent_id.clone();
                let attempt_id = attempt_id.clone();
                let child_sid = child_sid.clone();
                let stats = live_stats.clone();
                tokio::task::spawn_local(async move {
                    let mut interval =
                        tokio::time::interval(std::time::Duration::from_millis(1500));
                    interval.tick().await; // skip immediate t=0 tick
                    loop {
                        tokio::select! {
                            biased;
                            () = stop.cancelled() => break,
                            _ = interval.tick() => {
                                let (tool_call_count, tools_used) = {
                                    let s = stats.lock();
                                    (s.tool_calls, s.tools_used.clone())
                                };
                                emit_xai_session_notification(
                                    &gw,
                                    &parent_sid,
                                    XaiUpdate::SubagentProgress {
                                        subagent_id: subagent_id.clone(),
                                        attempt_id: attempt_id.clone(),
                                        parent_session_id: parent_sid.0.to_string(),
                                        child_session_id: child_sid.clone(),
                                        duration_ms: started.elapsed().as_millis() as u64,
                                        turn_count: 1,
                                        tool_call_count,
                                        tokens_used: 0,
                                        context_window_tokens,
                                        context_usage_pct: 0,
                                        tools_used,
                                        error_count: 0,
                                    },
                                )
                                .await;
                            }
                        }
                    }
                })
            });

            let prompt = req.request.prompt.clone();
            let turn_res = child_agent
                .run_user_turn(&prompt, Some(32), cancel.clone(), |_| {})
                .await;
            inbox.close();

            progress_stop.cancel();
            if let Some(task) = progress_task {
                let _ = task.await;
            }
            // Keep `<parent_session_dir>/subagents/<child_sid>/` on disk so subsequent
            // `send_subagent_message` wakes and `task(resume_from=...)` calls preserve full context.
            let duration_ms = started.elapsed().as_millis() as u64;

            match turn_res {
                Ok(outcome) => {
                    let was_cancelled = cancel.is_cancelled();
                    let tool_calls = child_agent.meta.tool_calls as u32;
                    let turns = outcome.turns_total as u32;
                    let total_tokens = outcome.input_tokens + outcome.output_tokens;
                    if let Some(ref gw) = gateway {
                        emit_xai_session_notification(
                            gw,
                            &parent_sid,
                            XaiUpdate::SubagentFinished {
                                subagent_id: subagent_id.clone(),
                                attempt_id,
                                child_session_id: child_sid.clone(),
                                status: if was_cancelled {
                                    "cancelled"
                                } else {
                                    "completed"
                                }
                                .to_string(),
                                error: None,
                                tool_calls,
                                turns,
                                duration_ms,
                                tokens_used: total_tokens,
                                output: Some(outcome.reply.clone()),
                                will_wake: false,
                            },
                        )
                        .await;
                    }
                    ChildRunOutput {
                        result: SubagentResult {
                            success: !was_cancelled,
                            output: Arc::from(outcome.reply),
                            error: None,
                            cancelled: was_cancelled,
                            subagent_id,
                            child_session_id: child_sid,
                            tool_calls,
                            turns,
                            duration_ms,
                            tokens_used: outcome.input_tokens,
                            output_tokens_used: outcome.output_tokens,
                            total_tokens_used: total_tokens,
                            subagent_type,
                            ..Default::default()
                        },
                        completion_data: (),
                        snapshot_ref: None,
                    }
                }
                Err(err) => {
                    let was_cancelled = cancel.is_cancelled();
                    let err_msg = err.to_string();
                    if let Some(ref gw) = gateway {
                        emit_xai_session_notification(
                            gw,
                            &parent_sid,
                            XaiUpdate::SubagentFinished {
                                subagent_id: subagent_id.clone(),
                                attempt_id,
                                child_session_id: child_sid.clone(),
                                status: if was_cancelled { "cancelled" } else { "failed" }
                                    .to_string(),
                                error: Some(err_msg.clone()),
                                tool_calls: child_agent.meta.tool_calls as u32,
                                turns: child_agent.meta.turn as u32,
                                duration_ms,
                                tokens_used: child_agent.meta.total_tokens,
                                output: None,
                                will_wake: false,
                            },
                        )
                        .await;
                    }
                    ChildRunOutput {
                        result: SubagentResult {
                            success: false,
                            output: Arc::from(""),
                            error: Some(err_msg),
                            cancelled: was_cancelled,
                            subagent_id,
                            child_session_id: child_sid,
                            duration_ms,
                            subagent_type,
                            ..Default::default()
                        },
                        completion_data: (),
                        snapshot_ref: None,
                    }
                }
            }
        })
    }

    fn validate_type(
        &self,
        _subagent_type: String,
        _parent_session_id: String,
    ) -> Self::ValidateFuture {
        Box::pin(async { SubagentValidateTypeOutcome::Ok })
    }

    fn describe_type(
        &self,
        _subagent_type: String,
        _harness_agent_type: Option<String>,
        _parent_session_id: String,
    ) -> Self::DescribeFuture {
        Box::pin(async { SubagentDescribeOutcome::Unavailable })
    }

    fn on_completed(
        &self,
        completion: ChildCompletion<Self::CompletionData>,
        terminal_published: Box<dyn FnOnce() + Send>,
    ) {
        if completion.disposition.backgrounded
            && completion.disposition.should_surface
            && let Some(ref tx) = self.wake_tx
        {
            let status = if completion.result.cancelled {
                "cancelled"
            } else if completion.result.success {
                "completed"
            } else {
                "failed"
            };
            let detail = if let Some(ref err) = completion.result.error {
                format!("Error: {err}")
            } else {
                truncate_utf8(&completion.result.output, 8192)
            };
            let body = format!(
                "Background subagent '{}' ({}) {status} in {:.1}s.\n\nResult:\n{detail}",
                completion.request.description,
                completion.request.id,
                completion.result.duration_ms as f64 / 1000.0,
            );
            let _ = tx.send(BackgroundWakeEvent {
                prompt_id: format!("subagent-completed-{}", completion.request.id),
                message: xai_grok_tools::reminders::wrap_reminder(&body),
                task_id: Some(completion.request.id.clone()),
                enqueued_at: Instant::now(),
                delivered: None,
            });
        }
        terminal_published();
    }

    fn supports_wake(&self) -> bool {
        true
    }

    fn durable_resume_type(&self, resume_id: &str, _parent_session_id: &str) -> Option<String> {
        let valid_id = validate_session_id(resume_id).ok()?;
        let dir = self.parent_session_dir.join("subagents").join(valid_id);
        dir.join("session.json")
            .is_file()
            .then(|| "general-purpose".to_string())
    }
}

// ---------------------------------------------------------------------------
// Small presentation & conversion helpers
// ---------------------------------------------------------------------------

fn handle_goal_tool_update(
    session_dir: &std::path::Path,
    input: xai_grok_tools::implementations::grok_build::update_goal::UpdateGoalInput,
) -> UpdateGoalAck {
    use crate::freehand::acp_bridge::{load_prong_goal, save_prong_goal};

    let Some(mut goal) = load_prong_goal(session_dir) else {
        return UpdateGoalAck::Rejected {
            reason: RejectReason::HarnessDisabled,
            detail: "No active goal. Start one with `/goal <objective>` first.".to_string(),
        };
    };

    if input.completed == Some(true) {
        if goal.status != "active" {
            return UpdateGoalAck::Rejected {
                reason: RejectReason::NonActive,
                detail: format!("Cannot complete goal while status is '{}'.", goal.status),
            };
        }
        goal.status = "completed".to_string();
        if let Some(msg) = input.message.filter(|m| !m.trim().is_empty()) {
            goal.last_note = Some(msg);
        }
        save_prong_goal(session_dir, Some(&goal));
        return UpdateGoalAck::CompletedWithoutClassifier;
    }

    if let Some(reason) = input.blocked_reason.filter(|r| !r.trim().is_empty()) {
        if goal.status != "active" {
            return UpdateGoalAck::Rejected {
                reason: RejectReason::BlockedAgainstNonActive,
                detail: format!("Cannot mark goal blocked while status is '{}'.", goal.status),
            };
        }
        goal.status = "blocked".to_string();
        goal.last_note = Some(reason.clone());
        save_prong_goal(session_dir, Some(&goal));
        return UpdateGoalAck::Accepted {
            summary: format!("Goal marked blocked: {reason}"),
        };
    }

    let summary = input
        .message
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "Goal progress logged.".to_string());
    goal.last_note = Some(summary.clone());
    save_prong_goal(session_dir, Some(&goal));
    UpdateGoalAck::Accepted { summary }
}

fn format_tool_title(name: &str, args: &Value) -> String {
    match name {
        "run_terminal_cmd" => {
            let cmd = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            if cmd.is_empty() {
                "bash".to_string()
            } else {
                truncate_utf8(cmd, 80)
            }
        }
        "read_file" | "search_replace" | "write" => {
            let path = args
                .get("target_file")
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if path.is_empty() {
                name.to_string()
            } else {
                format!("{name} {path}")
            }
        }
        "grep" => {
            let pat = args
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or("");
            if pat.is_empty() {
                "grep".to_string()
            } else {
                format!("grep {}", truncate_utf8(pat, 60))
            }
        }
        "list_dir" => {
            let p = args
                .get("path")
                .or_else(|| args.get("target_directory"))
                .or_else(|| args.get("relative_workspace_path"))
                .and_then(Value::as_str)
                .unwrap_or(".");
            format!("list_dir {p}")
        }
        "task" => {
            let desc = args
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let subagent = args
                .get("subagent_type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "general-purpose");
            match (desc, subagent) {
                (Some(d), Some(st)) => format!("task ({st}): {}", truncate_utf8(d, 72)),
                (Some(d), None) => truncate_utf8(d, 80),
                (None, Some(st)) => format!("task ({st})"),
                (None, None) => "task".to_string(),
            }
        }
        "web_fetch" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if url.is_empty() {
                "web_fetch".to_string()
            } else {
                format!("web_fetch {}", truncate_utf8(url, 72))
            }
        }
        "send_subagent_message" => {
            let id = args
                .get("subagent_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if id.is_empty() {
                "send_subagent_message".to_string()
            } else {
                format!("send_subagent_message {}", truncate_utf8(id, 48))
            }
        }
        "get_task_output" | "kill_task" | "wait_tasks" => {
            let single = args
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(id) = single {
                format!("{name} {}", truncate_utf8(id, 48))
            } else if let Some(ids) = args.get("task_ids").and_then(Value::as_array) {
                match ids.len() {
                    0 => name.to_string(),
                    1 => ids
                        .first()
                        .and_then(Value::as_str)
                        .map(|id| format!("{name} {}", truncate_utf8(id, 48)))
                        .unwrap_or_else(|| name.to_string()),
                    n => format!("{name} ({n} tasks)"),
                }
            } else {
                name.to_string()
            }
        }
        "delete_file" => {
            let p = args
                .get("target_file")
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if p.is_empty() {
                "delete_file".to_string()
            } else {
                format!("delete_file {p}")
            }
        }
        _ => name.to_string(),
    }
}

fn map_acp_tool_kind(kind: Option<ToolKind>) -> acp::ToolKind {
    match kind {
        Some(ToolKind::Read) => acp::ToolKind::Read,
        Some(ToolKind::Edit) => acp::ToolKind::Edit,
        Some(ToolKind::Search) => acp::ToolKind::Search,
        Some(ToolKind::Execute | ToolKind::BackgroundTaskAction | ToolKind::KillTaskAction) => {
            acp::ToolKind::Execute
        }
        _ => acp::ToolKind::Other,
    }
}

fn tool_output_exit_code(output: &ToolOutput) -> i32 {
    match output {
        ToolOutput::Bash(b) => b.exit_code,
        _ => 0,
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &s[..end])
}
