//! Plan, yolo, auto, and permission mode transitions and toasts.

use super::ctx::{NO_SESSION_NOTICE, with_active_agent};
use super::queue::{maybe_drain_queue, note_peek_page_flip};
use super::settings::ui::{refresh_open_settings_modals, save_success_toast};
use crate::app::actions::Effect;
use crate::app::app_view::{ActiveView, AppView};
use agent_client_protocol as acp;
use xai_grok_telemetry::session_ctx::log_event;
use xai_grok_tools::types::SessionMode;

/// Show the current plan: if a plan file exists, open it in the preview overlay popover.
/// If no plan has been written yet, show a toast.
/// Delegates to `AgentView::show_plan_preview()`, which reads the session's `plan.md` from its session artifacts directory.
pub(super) fn dispatch_show_plan(app: &mut AppView) -> Vec<Effect> {
    with_active_agent(app, |agent| {
        if agent.plan_approval_view.is_some() {
            agent.reopen_plan_approval();
        } else {
            agent.show_plan_preview();
        }
    });
    vec![]
}

/// When already in plan mode: no-op with toast.
/// When a description is present, the mode switch and prompt send must be ordered.
/// The mode switch ACP call must complete before the prompt is dispatched.
pub(super) fn dispatch_enter_plan_mode(
    app: &mut AppView,
    description: Option<String>,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    let in_plan = agent.plan_mode_pending.unwrap_or(agent.plan_mode_active);
    if in_plan {
        app.show_toast("Already in plan mode. Use /view-plan to view the current plan.");
        return vec![];
    }

    let agent = app.agents.get_mut(&id).unwrap();
    let Some(session_id) = agent.session.session_id.clone() else {
        agent.show_toast(NO_SESSION_NOTICE);
        return vec![];
    };

    // Set optimistic pending state (same pattern as dispatch_cycle_mode).
    agent.stage_plan_mode(true);
    tracing::info!("Plan mode entered via /plan slash command");

    let mode_id = acp::SessionModeId::new("plan");

    if let Some(desc) = description {
        // Enqueue and drain: maybe_drain_queue does all synchronous turn setup (scrollback, start_turn, prompt_id) and returns a SendPrompt
        // We combine it with the mode switch into a single sequential effect so the mode switch completes before the prompt is sent
        // The description is a plain prompt: capture composer-recognized tokens like the normal submit path
        let skill_token_ranges = agent
            .prompt
            .slash_controller
            .recognized_token_ranges(&desc, &agent.session.models);
        agent
            .session
            .enqueue_prompt_with_skill_tokens(desc, skill_token_ranges);
        let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
        note_peek_page_flip(app, id, drain.page_flip_entry);
        let mut effects = Vec::with_capacity(1);
        for eff in drain.effects {
            match eff {
                Effect::SendPrompt {
                    agent_id,
                    text,
                    prompt_id,
                    skill_token_ranges,
                    ..
                } => {
                    effects.push(Effect::SetModeThenPrompt {
                        session_id: session_id.clone(),
                        mode_id: mode_id.clone(),
                        agent_id,
                        text,
                        prompt_id,
                        skill_token_ranges,
                    });
                }
                other => effects.push(other),
            }
        }
        // If drain was empty (not idle), emit only the mode switch; the prompt stays queued and will drain naturally when the agent idles
        if effects.is_empty() {
            effects.push(Effect::SetSessionMode {
                session_id,
                mode_id,
            });
        }
        effects
    } else {
        vec![Effect::SetSessionMode {
            session_id,
            mode_id,
        }]
    }
}

/// Set plan mode (on / off).
/// Plan mode is disabled in this lightweight build.
pub(super) fn set_plan_mode(
    app: &mut AppView,
    _kind: crate::app::actions::PlanModeKind,
) -> Vec<Effect> {
    if let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
    {
        agent.plan_mode_active = false;
        agent.plan_mode_pending = None;
        agent.show_toast("Plan mode is disabled in this lightweight build.");
    }
    vec![]
}

/// Format the `Plan mode` toast.
/// Non-destructive in both directions (unlike YOLO), so both ON and OFF use the uniform ✓ glyph.
/// Uses lowercase "on"/"off" via `save_success_toast`.
fn plan_mode_toast(kind: crate::app::actions::PlanModeKind) -> String {
    save_success_toast("Plan mode", kind.to_bool())
}

/// The single gate for client paths that ENABLE always-approve: `Some(reason)` iff `enabling` and the pin (`app.yolo_policy_block`) is set.
/// Every enabling path routes through here (or [`refuse_if_yolo_locked`]) so new paths stay gated by default; callers must NOT persist on a refusal.
pub(super) fn yolo_enable_blocked(app: &AppView, enabling: bool) -> Option<&'static str> {
    if enabling {
        app.yolo_policy_block
    } else {
        None
    }
}

/// `Vec<Effect>` wrapper for the persisting setters: on a refusal, toast and return `Some(vec![])` (no persist); `None` means proceed.
fn refuse_if_yolo_locked(app: &mut AppView, enabling: bool) -> Option<Vec<Effect>> {
    let warning = yolo_enable_blocked(app, enabling)?;
    app.show_toast(warning);
    Some(vec![])
}

/// Canonical "auto wins only when yolo is off" precedence.
/// The single source of truth for the yolo-over-auto rule, applied at every reconnect, session-seed, and auth-meta call site.
/// Callers pass the already-resolved auto signal (a per-session flag or a `permission_mode == Some("auto")` test).
pub(crate) fn effective_auto(yolo: bool, auto: bool) -> bool {
    !yolo && auto
}

/// When the auto gate is off, force the displayed permission mode off Auto and clear every agent's per-session auto flag.
/// The UI / Shift+Tab cycle / settings snapshot and each tab's badge then never show Auto while the feature is disabled.
/// Shared by the startup reconcile and the mid-session kill-switch.
pub(crate) fn downgrade_displayed_auto_if_gated(app: &mut AppView) {
    if app.auto_mode_gate {
        return;
    }
    for agent in app.agents.values_mut() {
        agent.session.auto_mode = false;
    }
    if let Some(dashboard) = app.dashboard.as_mut()
        && dashboard.pending_mode == crate::views::dashboard::DashboardDispatchMode::Auto
    {
        dashboard.pending_mode = crate::views::dashboard::DashboardDispatchMode::Normal;
    }
    if app.current_ui.permission_mode.as_deref() == Some("auto") {
        app.current_ui.permission_mode = Some("ask".into());
    }
}

/// Whether a newly created session should start with the Auto display flag set: the gate is on, the current UI mode is Auto, and yolo is not winning.
/// Mirrors the canonical `auto && !yolo` precedence used on the wire (`ClientCapabilities` / `SessionFlags`).
/// The `auto_mode_gate` check is defense-in-depth so a stale `current_ui == "auto"` can never seed a new session into Auto when gated off.
pub(super) fn inherit_auto_mode(app: &AppView) -> bool {
    app.auto_mode_gate
        && effective_auto(
            app.default_yolo,
            app.current_ui.permission_mode.as_deref() == Some("auto"),
        )
}

/// Keep the active session's `auto_mode` display flag in lockstep with the applied canonical permission mode.
/// The canonical (`app.current_ui.permission_mode`) is the single value every mode-change path finalizes.
/// The cycle, the settings setter, and the rollback all write it.
fn permission_mode_agent_id(app: &AppView) -> Option<crate::app::agent::AgentId> {
    match app.active_view {
        ActiveView::Agent(id) => Some(id),
        ActiveView::Welcome | ActiveView::AgentDashboard => None,
    }
}

pub(super) fn sync_active_auto_flag(app: &mut AppView) {
    let is_auto = app.current_ui.permission_mode.as_deref() == Some("auto");
    if let Some(id) = permission_mode_agent_id(app)
        && let Some(agent) = app.agents.get_mut(&id)
    {
        agent.session.auto_mode = effective_auto(agent.session.is_yolo(), is_auto);
    }
    // Keep `/auto` feature-gate visibility in lockstep across slash surfaces.
    app.sync_permission_mode_slash_gate();
}

/// State-only `permission_mode` (YOLO) mutation; also called from rollback.
/// Flips to ON are refused while the pin is set.
pub(super) fn set_yolo_mode_inner(app: &mut AppView, new: bool) {
    if yolo_enable_blocked(app, new).is_some() {
        tracing::warn!("always-approve enable blocked by managed policy");
        return;
    }
    // Global mirrors update unconditionally (even if the user navigated away from the agent mid-rollback)
    // Per-agent state is gated below
    app.default_yolo = new;
    app.permission_mode_from_soft_default = false;
    // Write-only mirror; see fn doc-comment
    app.current_ui.permission_mode = Some(if new { "always-approve" } else { "ask" }.to_string());

    let Some(id) = permission_mode_agent_id(app) else {
        return;
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return;
    };

    let previous_state = agent.session.is_yolo();

    // A choice made before the session binds only reaches the agent through the staged word
    let unbound = agent.session.session_id.is_none();
    // This toggle owns always-approve only, so a staged Auto keeps its own choice
    let always_approve = crate::app::actions::PermissionModeKind::AlwaysApprove.as_canonical();
    if new {
        if unbound || agent.deferred_permission_mode.is_some() {
            agent.deferred_permission_mode = Some(always_approve);
        }
    } else if agent.deferred_permission_mode == Some(always_approve) {
        agent.deferred_permission_mode =
            Some(crate::app::actions::PermissionModeKind::Ask.as_canonical());
    }

    // Drain ordering invariant: flag flip BEFORE the drain (see fn doc-comment)
    // Do NOT reorder these without re-reading the contract
    agent.session.yolo_mode = new;

    if new {
        // YOLO ON: auto-approve all queued permissions
        // Drain runs even on idempotent re-dispatch
        // Prefers `AllowOnce`; falls back to `Cancelled` (never `AllowAlways`)
        agent.last_permission_click = None;
        for perm in agent.permission_queue.drain(..) {
            if let Some(allow) = perm
                .options
                .iter()
                .find(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
            {
                perm.request
                    .response_tx
                    .send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Selected(
                            acp::SelectedPermissionOutcome::new(allow.option_id.clone()),
                        ),
                    )))
                    .ok();
            } else {
                perm.request
                    .response_tx
                    .send(Ok(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Cancelled,
                    )))
                    .ok();
            }
        }
        super::permissions::restore_permission_stashes(agent);
    }

    // Telemetry and tracing fire only on a real state change
    if previous_state != new {
        let from_mode = if agent.plan_mode_pending.unwrap_or(agent.plan_mode_active) {
            "plan"
        } else if previous_state {
            "bypass_permissions"
        } else {
            "default"
        };
        xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::YoloToggled {
            enabled: new,
            previous_state,
            trigger: xai_grok_telemetry::events::YoloTrigger::Pager,
            from_mode: Some(from_mode.to_owned()),
        });
        tracing::info!(target: "settings", key = "permission_mode", value = new, "setting changed");
    }
}

fn capture_prev_permission_canonical(app: &AppView, prev_yolo: bool) -> &'static str {
    if prev_yolo {
        "always-approve"
    } else {
        match app.current_ui.permission_mode.as_deref() {
            Some("default") => "default",
            Some("auto") => "auto",
            _ => "ask",
        }
    }
}

/// Set permission mode by typed kind.
/// Auto-mode-only build: all permission mode selections resolve to Auto-review.
pub(super) fn set_permission_mode(
    app: &mut AppView,
    _kind: crate::app::actions::PermissionModeKind,
) -> Vec<Effect> {
    let kind = crate::app::actions::PermissionModeKind::Auto;
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let (prev_yolo, session_id) = app
        .agents
        .get(&id)
        .map(|a| (a.session.is_yolo(), a.session.session_id.clone()))
        .unwrap_or((false, None));
    let prev_canonical = capture_prev_permission_canonical(app, prev_yolo);

    set_yolo_mode_inner(app, false);
    app.current_ui.permission_mode = Some("auto".to_string());

    if let Some(agent) = app.agents.get_mut(&id)
        && (agent.session.session_id.is_none() || agent.deferred_permission_mode.is_some())
    {
        agent.deferred_permission_mode = Some("auto");
    }

    refresh_open_settings_modals(app);
    sync_active_auto_flag(app);
    app.show_toast(&permission_mode_toast(kind));

    vec![Effect::PersistPermissionMode {
        canonical: "auto",
        session_id,
        persist: crate::app::actions::PermissionModePersist::WithRollback(prev_canonical),
    }]
}

/// Build the toast for a `permission_mode` commit.
/// `AlwaysApprove` reuses `yolo_toast(true)` (destructive).
/// `Ask` and `Default` get dedicated "Permission mode: ..." toasts matching the picker brand.
pub(super) fn permission_mode_toast(kind: crate::app::actions::PermissionModeKind) -> String {
    use crate::app::actions::PermissionModeKind;
    match kind {
        PermissionModeKind::AlwaysApprove => yolo_toast(true),
        PermissionModeKind::Auto => "\u{2713} Permission mode: Auto-review".to_string(),
        PermissionModeKind::Ask => "\u{2713} Permission mode: Ask".to_string(),
        PermissionModeKind::Default => "\u{2713} Permission mode: Default".to_string(),
    }
}

/// YOLO-ON toast when plan mode is active.
/// Always-approve turns on the permission fast path, but the shell's plan-mode gate still rejects non-plan-file edits.
/// The standard "all tool actions auto-run" copy would overpromise.
pub(super) const YOLO_ON_UNDER_PLAN_TOAST: &str =
    "\u{26A0} Always-approve ON: plan mode still blocks file edits until you exit plan mode";

/// Build the YOLO toast: ⚠ on ON (destructive), ✓ on OFF (safe default).
fn yolo_toast(new: bool) -> String {
    if new {
        // Warning glyph and consequence; only post-commit feedback
        "\u{26A0} Always-approve ON: all tool actions auto-run".to_string()
    } else {
        // OFF restores safe default: uniform ✓ glyph
        save_success_toast("Always-approve", false)
    }
}

/// Toggle YOLO mode (Ctrl+O keybinding path) — disabled in Auto-mode-only build.
/// Shift+Tab mode cycle from the agent chat view: the shared cycle body plus plan-nudge acceptance telemetry (the nudge advertises this chord).
/// The dashboard peek calls [`dispatch_cycle_mode_and_sync`] instead.
/// A peeked agent (whose prompt the user is not looking at) never attributes an accept and never collapses Auto/Always-Approve for the nudge jump.
pub(super) fn dispatch_cycle_mode(app: &mut AppView) -> Vec<Effect> {
    // Capture the pre-cycle nudge visibility and plan state so only a transition into Plan while the nudge is on screen attributes as an acceptance
    // A disabled/absent nudge never emits
    let (nudge_showing, in_plan_before) = active_agent_plan_nudge_state(app);
    // Both nudge shortcuts mutate before the shared body runs its guards, so refuse here on the same terms
    if cycle_refuses(app) {
        return dispatch_cycle_mode_and_sync(app);
    }
    // Tip copy promises Plan in one Shift+Tab; collapse Auto/Always-Approve to ask first so the ring's Normal-to-Plan arm is the sole Plan entry
    let mut effects = collapse_to_ask_for_nudge_jump(app).unwrap_or_default();
    // An agent that publishes its own modes puts Ask before Plan, so the cycle would take two presses
    match jump_to_published_plan_for_nudge(app) {
        Some(jump) => {
            // The jump skips the shared body, which owns both halves of the sync contract
            app.permission_mode_from_soft_default = false;
            effects.extend(jump);
            sync_active_auto_flag(app);
        }
        None => effects.extend(dispatch_cycle_mode_and_sync(app)),
    }
    // Re-read only `in_plan`, via the same mut agent handle used to retire the nudge: entering Plan with the nudge up is an acceptance
    if nudge_showing
        && !in_plan_before
        && let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
        && agent.plan_mode_pending.unwrap_or(agent.plan_mode_active)
    {
        log_event(xai_grok_telemetry::events::ContextualTip {
            tip: xai_grok_telemetry::events::ContextualTipKind::PlanMode,
            action: xai_grok_telemetry::events::ContextualTipAction::Accepted,
        });
        // Retire the now-stale nudge so one impression maps to at most one acceptance
        // A full mode loop back to Plan within the ~3s TTL would otherwise re-emit; the undo and image tips clear on accept the same way
        let _ = agent;
    }
    effects
}

/// Whether the shared cycle body will refuse this press and only show a toast.
/// The shared body owns the toasts, so callers hand the press to it rather than repeat them.
fn cycle_refuses(app: &AppView) -> bool {
    if app.reconnect_pending {
        return true;
    }
    let ActiveView::Agent(id) = app.active_view else {
        return false;
    };
    app.agents
        .get(&id)
        .is_some_and(|agent| agent.is_post_turn_build_starting())
}

/// Sends the active agent straight to Plan when the plan nudge is showing and the agent
/// publishes its own modes. Returns `None` when the ordinary cycle should run instead.
/// Agent-view only, so a peeked agent's unseen nudge never changes its cycle.
fn jump_to_published_plan_for_nudge(app: &mut AppView) -> Option<Vec<Effect>> {
    let ActiveView::Agent(id) = app.active_view else {
        return None;
    };
    let agent = app.agents.get_mut(&id)?;
    return None;
    if agent.effective_session_mode().is_plan() {
        return None;
    }
    let session_id = agent.session.session_id.clone()?;
    let name = agent
        .available_modes
        .iter()
        .find(|mode| {
            mode.id
                .0
                .parse::<SessionMode>()
                .is_ok_and(|id| id.is_plan())
        })
        .map(|mode| mode.name.clone())?;

    agent.stage_session_mode(SessionMode::Plan);
    agent.show_mode_switch_banner(&name);
    Some(vec![Effect::SetSessionMode {
        session_id,
        mode_id: acp::SessionModeId::new(SessionMode::Plan.as_id()),
    }])
}

/// Auto-mode-only build: never collapse Auto-review to Ask.
fn collapse_to_ask_for_nudge_jump(_app: &mut AppView) -> Option<Vec<Effect>> {
    None
}

/// The Shift+Tab cycle body shared by the agent view and the dashboard peek.
/// That covers every arm (including the pre-session and policy-pin early returns) without per-arm edits.
/// Deliberately telemetry-free: the dashboard peek reuses it so it can't attribute a plan-nudge acceptance for an agent the user isn't viewing.
pub(super) fn dispatch_cycle_mode_and_sync(app: &mut AppView) -> Vec<Effect> {
    app.permission_mode_from_soft_default = false;
    let effects = dispatch_cycle_mode_inner(app);
    sync_active_auto_flag(app);
    effects
}

/// The active agent's `(plan nudge visible, optimistically in plan mode)`, or `(false, false)` with no active agent.
/// Lets [`dispatch_cycle_mode`] attribute a shift+tab that turns plan mode on while the nudge shows as an acceptance.
pub(super) fn active_agent_plan_nudge_state(app: &AppView) -> (bool, bool) {
    let ActiveView::Agent(id) = app.active_view else {
        return (false, false);
    };
    match app.agents.get(&id) {
        Some(agent) => (
            false,
            agent.plan_mode_pending.unwrap_or(agent.plan_mode_active),
        ),
        None => (false, false),
    }
}

/// Mode cycling disabled (Default + Auto-review is the sole active mode).
fn dispatch_cycle_mode_inner(app: &mut AppView) -> Vec<Effect> {
    if let ActiveView::Agent(id) = app.active_view
        && let Some(agent) = app.agents.get_mut(&id)
    {
        agent.plan_mode_active = false;
        agent.plan_mode_pending = None;
        agent.show_toast("Auto-review is the only active mode");
    }
    vec![]
}

/// One Shift+Tab target, either a session mode or a permission on top of the default mode.
#[derive(PartialEq)]
enum ModeChoice {
    Session(SessionMode),
    Auto,
    AlwaysApprove,
}

/// The Shift+Tab order, with the banner name for each choice.
fn mode_choices(
    agent: &crate::app::agent_view::AgentView,
    auto_gate: bool,
) -> Vec<(ModeChoice, String)> {
    let mut choices = published_mode_choices(agent);
    if choices.is_empty() {
        choices = vec![
            (ModeChoice::Session(SessionMode::Default), "Normal".into()),
            (ModeChoice::Session(SessionMode::Plan), "Plan".into()),
        ];
    }
    if auto_gate {
        choices.push((ModeChoice::Auto, "Auto-review".into()));
    }
    choices.push((ModeChoice::AlwaysApprove, "Always-Approve".into()));
    choices
}

/// The modes the agent publishes, in place of the built-in Normal and Plan.
fn published_mode_choices(agent: &crate::app::agent_view::AgentView) -> Vec<(ModeChoice, String)> {
    agent
        .available_modes
        .iter()
        .filter_map(|mode| {
            let id: SessionMode = mode.id.0.parse().ok()?;
            Some((ModeChoice::Session(id), mode.name.clone()))
        })
        .collect()
}

/// The next choice, plus the warning when policy refuses Always-Approve.
fn next_choice<'a>(
    choices: &'a [(ModeChoice, String)],
    permission: Option<ModeChoice>,
    mode: &SessionMode,
    yolo_locked: Option<&'static str>,
) -> (Option<&'a (ModeChoice, String)>, Option<&'static str>) {
    // Shift+Tab exits the session mode and keeps the permission already on
    let stays = permission.is_some() && *mode != SessionMode::Default;
    let current = permission.unwrap_or(ModeChoice::Session(mode.clone()));
    let mut next_index = choices
        .iter()
        .position(|(choice, _)| *choice == current)
        .map_or(0, |index| {
            if stays {
                index
            } else {
                (index + 1) % choices.len()
            }
        });

    let blocked = match choices.get(next_index).map(|(choice, _)| choice) {
        Some(ModeChoice::AlwaysApprove) => yolo_locked,
        _ => None,
    };
    if blocked.is_some() {
        next_index = 0;
    }
    (choices.get(next_index), blocked)
}

/// Turns on the permission for this choice and returns the canonical name to persist.
fn apply_choice_permission(
    app: &mut AppView,
    next: &ModeChoice,
    in_yolo: bool,
    in_auto: bool,
    blocked: bool,
) -> Option<&'static str> {
    match next {
        ModeChoice::AlwaysApprove if in_yolo => None,
        ModeChoice::AlwaysApprove => {
            set_yolo_mode_inner(app, true);
            Some("always-approve")
        }
        ModeChoice::Auto => {
            set_yolo_mode_inner(app, false);
            app.current_ui.permission_mode = Some("auto".into());
            Some("auto")
        }
        ModeChoice::Session(_) if in_yolo || in_auto || blocked => {
            set_yolo_mode_inner(app, false);
            Some("ask")
        }
        ModeChoice::Session(_) => None,
    }
}
