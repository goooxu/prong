//! Dashboard state types: `DashboardState`, `DashboardRowId`, filters, grouping, persistence.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;

use super::animation::PaintedAnimations;
use super::peek::PeekPanelState;
use super::row::DashboardRow;
use crate::actions::ActionRegistry;
use crate::app::actions::Action;
use crate::app::agent::AgentId;
use crate::app::app_view::InputOutcome;
use crate::input::line_editor::{LineEditOutcome, LineEditor};
use crate::key;
use crate::views::prompt_widget::{PromptEvent, PromptWidget};
use xai_grok_shell::session::persistence::MAX_TITLE_SCALARS as MAX_RENAME_SCALARS;

const PROMPT_MULTI_CLICK_MS: u128 = 300;

/// Stable identity for a dashboard row.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DashboardRowId {
    TopLevel(AgentId),
    /// A leader-roster-only row: a session hosted by the leader (or a remote host) that this client is NOT locally attached to.
    /// Keyed by the roster `session_id`.
    /// Not locally controllable.
    Roster {
        session_id: String,
    },
    Workspace {
        session_id: String,
    },
}

impl DashboardRowId {
    pub fn is_workspace(&self) -> bool {
        matches!(self, Self::Workspace { .. })
    }

    pub(crate) fn matches_top_level_agent(&self, agent_id: AgentId) -> bool {
        matches!(self, Self::TopLevel(id) if *id == agent_id)
    }

    pub(crate) fn is_owned_by_agent(&self, agent_id: AgentId) -> bool {
        matches!(self, Self::TopLevel(id) if *id == agent_id)
    }
}

pub(crate) struct PeekViewportLease {
    pub row: DashboardRowId,
    pub snapshot: crate::scrollback::state::ViewportSnapshot,
    pub page_flip_entry: Option<crate::scrollback::EntryId>,
}

pub(crate) fn scrollback_mut_for_row<'a>(
    row: &DashboardRowId,
    agents: &'a mut indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
) -> Option<&'a mut crate::scrollback::state::ScrollbackState> {
    match row {
        DashboardRowId::TopLevel(id) => agents.get_mut(id).map(|a| &mut a.scrollback),
        DashboardRowId::Roster { .. } | DashboardRowId::Workspace { .. } => None,
    }
}

pub(crate) fn scrollback_available_for_row(
    row: &DashboardRowId,
    agents: &indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
) -> bool {
    match row {
        DashboardRowId::TopLevel(id) => agents.contains_key(id),
        DashboardRowId::Roster { .. } | DashboardRowId::Workspace { .. } => false,
    }
}

/// A dispatch-input send (spawn a new session) stashed while a clipboard attachment probe is
/// off-thread.
#[derive(Debug)]
pub(crate) struct DeferredDispatchSend {
    pub(crate) attach: bool,
}

/// A peek-reply send (reply to an existing agent) stashed while a clipboard attachment probe is off-thread.
/// `row` pins the reply's target so a peek that closed or moved to another row drops the stash instead of replying to the wrong agent.
#[derive(Debug)]
pub(crate) struct DeferredPeekSend {
    pub(crate) row: DashboardRowId,
    pub(crate) attach: bool,
}

/// Persistent identity for a pinned/reordered row. Rows whose underlying session has not yet been
/// created (and thus have no `session_id`) cannot be persisted; they survive only in-memory across
/// the current process lifetime.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PersistedRowId {
    TopLevel { session_id: String },
}

impl PersistedRowId {
    /// On-disk serialisation: `top:<session_id>`.
    pub fn to_key(&self) -> String {
        match self {
            Self::TopLevel { session_id } => format!("top:{session_id}"),
        }
    }

    /// Parse a persisted key back.
    /// Returns `None` for malformed input. A `sub:` key is a pinned or reordered subagent row from
    /// before those rows were removed; dropping it keeps the rest of the dashboard config loadable.
    pub fn from_key(s: &str) -> Option<Self> {
        let sid = s.strip_prefix("top:")?;
        if sid.is_empty() {
            return None;
        }
        Some(Self::TopLevel {
            session_id: sid.to_string(),
        })
    }
}

/// Window within which a second confirming gesture (`Ctrl+X`, a `[✗]` click, or `y`) deletes the armed row.
/// Also reused by the dashboard-overlay stop for its double-press close confirm.
pub const CONFIRM_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// How long after a send an empty Enter still counts as an echo of that send.
/// One second covers the default key auto-repeat delay on macOS (375 ms), Windows (500 ms), and GNOME (500 ms).
const SEND_ECHO_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) fn send_echo_window_open(since_send: std::time::Duration) -> bool {
    since_send < SEND_ECHO_WINDOW
}

/// Coarse state used for the dashboard grouping.
///
/// See [`super::row::classify_top_level`] for the mapping rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(test, derive(strum::EnumIter))]
pub enum RowState {
    /// Pending permission OR pending ask_user_question.
    NeedsInput,
    /// Live turn or command running.
    Working,
    /// Alive, idle.
    Idle,
    /// A roster-only session: idle / dormant in another pager process and never loaded in this one.
    /// Local agents never classify as `Inactive` (see `classify_top_level`); only `roster_activity_to_state` produces it, so the "Idle" section
    /// stays focused on sessions you're actively cycling between.
    Inactive,
    /// Finished, with status == "completed".
    Completed,
    /// Finished, with status in ("failed", "cancelled").
    Failed,
}

impl RowState {
    /// Only settled rows may be deleted; working and waiting-for-user rows must remain intact.
    pub fn allows_delete(self) -> bool {
        matches!(
            self,
            Self::Idle | Self::Inactive | Self::Completed | Self::Failed
        )
    }

    /// Sort priority used inside a state group: higher = floats up.
    /// Pinned rows always float to the absolute top regardless of state.
    pub fn group_priority(self) -> u8 {
        match self {
            Self::NeedsInput => 6,
            Self::Working => 5,
            Self::Idle => 3,
            // Below Idle (these aren't loaded here, so they're less immediately
            // actionable) but above Done/Failed (they're still live, resumable sessions)
            Self::Inactive => 2,
            Self::Completed => 1,
            Self::Failed => 0,
        }
    }

    /// Human-readable group header.
    pub fn group_label(self) -> &'static str {
        match self {
            // Shorter, punchier labels
            // "Done" reads cleaner as a group header than the past-tense "Completed" did
            Self::NeedsInput => "Awaiting",
            Self::Working => "Working",
            Self::Idle => "Idle",
            Self::Inactive => "Inactive",
            Self::Completed => "Done",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DashboardStopAction {
    Stop,
    Archive,
    Close,
}

impl DashboardStopAction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Archive => "archive",
            Self::Close => "close",
        }
    }

    pub(crate) fn confirmation_label(self) -> Option<&'static str> {
        match self {
            Self::Stop => None,
            Self::Archive => Some("archive this session"),
            Self::Close => Some("close this session"),
        }
    }
}

/// Stable identity for a collapsible/selectable dashboard section header.
/// Sections only exist in [`Grouping::State`] mode: the cross-cutting "Pinned" block plus one section per [`RowState`] group.
/// Keyed by the stable group identity (not a positional index) so collapse / selection survive re-sorting and row churn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SectionKey {
    /// The "Pinned" block header.
    Pinned,
    /// A per-state group header (Working / Awaiting / Idle / …).
    State(RowState),
}

pub use crate::views::dashboard::actions_focus::ActionsFocus;
pub(crate) use crate::views::dashboard::actions_focus::Step;

/// A keyboard-navigable cursor target in the dashboard list: a collapsible section header or a row.
/// Built in display order (see `render::focusables`) so Up/Down navigation and the section/row cursor stay in lockstep with what the renderer paints.
/// A collapsed section contributes only its header (its rows are absent), so nav skips hidden rows.
#[derive(Debug, Clone, PartialEq)]
pub enum Focusable {
    Section(SectionKey),
    Row(DashboardRowId),
    /// The Idle group's "N more" toggle row.
    /// Present only when the Idle group is capped (more than `MAX_VISIBLE_IDLE` agents, the overflow older than the freshness window).
    /// Activating it (Enter / click) flips [`DashboardState::idle_show_all`].
    IdleOverflow,
}

/// Grouping mode for the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Grouping {
    /// Group by `RowState` (the default).
    #[default]
    State,
    /// Group by working directory (one section per cwd).
    Directory,
}

impl Grouping {
    pub fn toggled(self) -> Self {
        match self {
            Self::State => Self::Directory,
            Self::Directory => Self::State,
        }
    }
}

impl From<crate::app::workspace_layout::WorkspaceGrouping> for Grouping {
    fn from(grouping: crate::app::workspace_layout::WorkspaceGrouping) -> Self {
        match grouping {
            crate::app::workspace_layout::WorkspaceGrouping::State => Self::State,
            crate::app::workspace_layout::WorkspaceGrouping::Directory => Self::Directory,
        }
    }
}

/// A filter for the visible rows. Parsed from the dispatch input; see [`parse_filter`]. The
/// dispatcher applies it in [`super::row::apply_filter`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Filter {
    /// Show everything.
    #[default]
    None,
    /// Match by agent label (`a:<name>`).
    /// Case-insensitive substring.
    Agent(String),
    /// Match by row state (`s:<state>`).
    State(RowState),
    /// Free-text substring match against label and cwd display.
    Substring(String),
}

impl Filter {
    pub fn from_value(v: FilterValue) -> Self {
        match v {
            FilterValue::None => Self::None,
            FilterValue::Agent(s) => {
                if s.trim().is_empty() {
                    Self::None
                } else {
                    Self::Agent(s)
                }
            }
            FilterValue::State(rs) => Self::State(rs),
            FilterValue::Substring(s) => {
                if s.trim().is_empty() {
                    Self::None
                } else {
                    Self::Substring(s)
                }
            }
        }
    }

    /// Whether this filter would hide any rows.
    /// Used to decide whether `Esc` should clear the filter before exiting.
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Transport type for the [`Action::DashboardSetFilter`] action.
/// Kept separate from [`Filter`] so the action stays `Debug + Clone` without requiring `Filter` to be `Hash`.
#[derive(Debug, Clone)]
pub enum FilterValue {
    None,
    Agent(String),
    State(RowState),
    Substring(String),
}

/// Persisted dashboard configuration stored under `[dashboard]` in `~/.grok/config.toml`. Lenient:
/// corrupted fields fall back to defaults.
#[derive(Debug, Clone, Default)]
pub struct PersistedDashboard {
    pub enabled: bool,
    pub grouping: Grouping,
    pub pinned: BTreeSet<PersistedRowId>,
    pub reorder: Vec<PersistedRowId>,
}

impl PersistedDashboard {
    /// Construct a `PersistedDashboard` with feature-flag defaults.
    pub fn defaults() -> Self {
        Self {
            enabled: true,
            grouping: Grouping::default(),
            pinned: BTreeSet::new(),
            reorder: Vec::new(),
        }
    }
}

/// In-memory dashboard state. Refreshed every render frame off `app.agents`. Selection is keyed by
/// `DashboardRowId` so a rename / reorder / completion does not invalidate the cursor as long as
/// the row's id is stable.
pub struct DashboardState {
    /// Currently selected row id.
    /// May be `None` when no rows are visible.
    pub selected: Option<DashboardRowId>,
    /// Hover target for visual feedback.
    pub hovered_row: Option<DashboardRowId>,
    /// Section-header cursor target.
    /// When `Some`, a collapsible section title (e.g. "Working") holds the cursor instead of a row or the `+ New Agent` button.
    /// Mutually exclusive with [`Self::selected`] and [`Self::actions_focus`].
    pub selected_section: Option<SectionKey>,
    /// Hovered section header (mouse-move driven); the renderer brightens its text.
    /// Independent of [`Self::hovered_row`].
    pub hovered_section: Option<SectionKey>,
    /// Sections the user has collapsed (their rows are hidden).
    /// In-memory for the dashboard's lifetime; keyed by stable [`SectionKey`].
    pub collapsed_sections: std::collections::HashSet<SectionKey>,
    /// Cursor sits on the Idle group's "N more" overflow toggle row.
    /// The fourth cursor target; mutually exclusive with [`Self::selected`], [`Self::selected_section`], and [`Self::actions_focus`]
    /// (enforced via the `focus_*` helpers).
    pub selected_idle_overflow: bool,
    /// Mouse is hovering the Idle overflow toggle row; the renderer brightens its text.
    /// Independent of [`Self::hovered_row`].
    pub hovered_idle_overflow: bool,
    /// When `true`, the Idle group shows every agent; when `false` (default) it caps to the `MAX_VISIBLE_IDLE` most-recent agents plus anything still
    /// inside the freshness window, folding the rest behind the overflow row.
    /// In-memory only (resets on pager restart), like section collapse.
    pub idle_show_all: bool,
    /// V1-only config layout; dashboard v2 derives these fields from `WorkspaceView`.
    pub pinned: BTreeSet<DashboardRowId>,
    pub reorder: Vec<DashboardRowId>,
    pub grouping: Grouping,
    /// Last v2 grouping observed by the renderer; transition detection only.
    workspace_grouping: Option<Grouping>,
    pub filter: Filter,
    /// Search mode (toggled by `Ctrl+/`). While active the [`Self::dispatch`] buffer is interpreted as
    /// a live filter query rather than a prompt: every keystroke reparses into.
    pub search_mode: bool,
    /// Dispatch / filter input widget.
    pub dispatch: PromptWidget,
    /// Effects queued by dashboard input (e.g. slash MRU persist after Tab accept).
    pub(crate) pending_effects: Vec<crate::app::actions::Effect>,
    /// In-flight deferred clipboard attachment probes for this dashboard.
    /// A send while `> 0` is stashed per surface so a paste-then-immediate-send never builds content blocks before the image attaches.
    pub(crate) paste_probe_in_flight: usize,
    /// A dispatch-input send deferred until the in-flight paste probe(s) complete; re-issued (with the now-updated widget text) on completion.
    pub(crate) deferred_dispatch_send: Option<DeferredDispatchSend>,
    /// A peek-reply send deferred the same way; per-surface slots so stashing one surface can never overwrite the other's pending send.
    pub(crate) deferred_peek_send: Option<DeferredPeekSend>,
    /// When the dispatch input last sent its text.
    /// `AppView` clears it on any key other than Enter.
    pub(crate) last_send_at: Option<Instant>,
    /// Peek panel state (Space toggles).
    pub peek: Option<PeekPanelState>,
    /// Session-scoped guest viewport for the live-tail peek (capture once on select; sticky while the same row is peeked; restore on leave).
    pub(crate) peek_viewport: Option<PeekViewportLease>,
    /// Owned here (NOT inside [`PeekPanelState`]) because a widget carries a fuzzy-file-matcher daemon
    /// thread and the panel struct is rebuilt whenever the selection cursor lands on a row.
    pub peek_reply: PromptWidget,
    /// Last frame's screen rect of the peek reply input (the `❯ reply` row, or the reject-feedback slot in question mode).
    /// Mirrors [`Self::dispatch_rect`]: consumed by mouse handling for click-to-focus and drag text selection.
    /// `None` while the peek is closed.
    pub peek_reply_rect: Option<Rect>,
    /// Directory the reply's `@` file-search daemon is currently rooted at. Tracked so
    /// [`Self::ensure_peek_reply_cwd`] can skip a `retarget` (which drops the daemon so the next @-use
    /// rebuilds it) when the peeked agent's cwd hasn't actually changed.
    peek_reply_cwd: Option<PathBuf>,
    /// Cwd of the currently-peeked agent, recorded by the render pass (which has the agents map).
    peek_reply_target_cwd: Option<PathBuf>,
    /// Inline-rename state for `Ctrl+R`: `Some` when the cursor is on a row and the user is mid-edit.
    pub rename: Option<RenameDraft>,
    /// Pending dispatch feedback toast (e.g. "✗ Session no longer exists").
    /// Rendered verbatim by `paint_dispatch_feedback_badge`; error messages are built via [`Self::set_error_toast`].
    pub error_toast: Option<String>,
    /// Row armed for delete, and when.
    /// A second gesture on the same row within [`CONFIRM_WINDOW`] deletes it (see [`Self::armed_delete_row`]); otherwise it lapses.
    /// Cleared on any focus change.
    pub delete_confirm: Option<(DashboardRowId, Instant)>,
    pub workspace_membership_mode: bool,
    /// Ctrl+X meaning for the selected v2 row in the current frame.
    pub(crate) selected_stop_action: Option<DashboardStopAction>,
    pub spinner_tick: u64,
    pub(crate) painted_animations: PaintedAnimations,
    /// Last frame's row layout: hit areas keyed by row id.
    /// Used by mouse handling to map (col, row) to a row id without scanning the row list a second time.
    pub row_rects: Vec<(DashboardRowId, Rect)>,
    /// Per-row `[✗]` hit areas, rebuilt each render; maps a click onto the delete gesture instead of a row select.
    pub row_delete_rects: Vec<(DashboardRowId, Rect)>,
    /// Row whose `[✗]` the mouse is over, so the renderer can tint it.
    pub hovered_delete: Option<DashboardRowId>,
    /// Roster session ids whose origin is a chat `conversation`; those can't be deleted from the dashboard yet, so they get no `[✗]` and don't arm.
    /// Rebuilt each render from the roster.
    pub conversation_row_ids: std::collections::HashSet<String>,
    /// Last frame's section-header hit areas keyed by [`SectionKey`].
    /// Used by mouse handling to map (col, row) to a section for click-to-toggle and hover.
    /// Rebuilt every render.
    pub section_rects: Vec<(SectionKey, Rect)>,
    /// Last frame's hit area for the Idle "N more" overflow toggle row, when painted.
    /// Consumed by mouse handling for click-to-toggle and hover.
    /// `None` when the Idle group isn't capped.
    pub idle_overflow_rect: Option<Rect>,
    /// Last frame's content-area rect for resize-aware peek toggling.
    pub last_area: Rect,
    /// When `Some(id)`, an agent conversation is attached as a popup overlay on top of the dashboard.
    pub attached_agent: Option<AgentId>,
    /// Hit rect for the popup's `[✗]` close affordance.
    /// Populated by the renderer when the popup chrome is painted; consumed by `handle_mouse` to dispatch a popup close on click.
    /// `None` when no popup is open or the popup is too small for the affordance.
    pub popup_close_rect: Option<Rect>,
    /// Outer rect of the popup overlay (border included). Populated by the renderer; consumed by
    /// `handle_mouse` to.
    pub popup_outer_rect: Option<Rect>,
    /// Hit area for the actions row's `+ New Agent` button.
    pub new_agent_button_hit: crate::app::agent_view::HitArea,
    /// Hit area for the actions row's `Open Previous` button (v2 workspace dashboard only).
    pub open_session_button_hit: crate::app::agent_view::HitArea,
    /// Hit area for the actions row's `Worktree Ctrl+w` hint; a click toggles worktree mode like the chord does.
    pub worktree_toggle_hit: crate::app::agent_view::HitArea,
    /// Items-area rect of the open slash-completion dropdown (set by `render_slash_dropdown`).
    /// Lets the mouse handler route a wheel / click inside the dropdown to the completion list rather than the row list.
    /// `None` when the dropdown is closed.
    pub slash_dropdown_items_area: Option<Rect>,
    /// Slash dropdown hit-test state from the renderer (see [`crate::views::slash_dropdown::RenderedDropdown`]).
    pub slash_dropdown_hit: crate::views::slash_dropdown::RenderedDropdown,
    /// Mirror of [`Self::slash_dropdown_items_area`] for the session-less `@` file-context picker dropdown (set by `render_file_search_dropdown`).
    pub file_search_dropdown_items_area: Option<Rect>,
    /// Two-focus model: `false` means the dispatch input bar is focused (typing); `true` means the
    /// overview list is focused (navigating).
    pub list_focused: bool,
    /// Last mouse position (col, row).
    /// Used by hover and double-click detection.
    pub last_mouse_pos: Option<(u16, u16)>,
    /// Last mouse-down on a row, with timestamp, used to detect a double-click as the "attach" gesture.
    pub last_click: Option<(DashboardRowId, Instant)>,
    /// Last mouse-down on dispatch / peek-reply (paste-chip double-click).
    pub last_prompt_click: Option<Instant>,
    /// Rect that closes the peek when clicked (`[×]`).
    pub peek_close_rect: Option<Rect>,
    /// Outer rect of the dispatch input box (set by `render_dashboard` when the box is painted).
    /// Consumed by the mouse handler so a click anywhere on the box focuses the input (i.e. clears `list_focused`) regardless of vim mode.
    /// `None` while peek mode or an attached-agent overlay replaces the input.
    pub dispatch_rect: Option<Rect>,
    /// Top of the visible row window.
    /// Clamped so the selected row stays visible.
    /// Wheel and PgUp/PgDn adjust this.
    pub viewport_offset: usize,
    /// True while the user is browsing the row list via the mouse wheel (or any pure-viewport scroll affordance).
    /// When set, [`Self::clamp_viewport`] skips its snap-to-selection pull-back so the viewport can travel past the selected row.
    /// Cleared on any selection-driven nav (arrow keys, click, filter rebuild, attach) so the viewport re-engages the selection follow.
    pub manual_scroll_active: bool,
    /// `Ctrl+.` opens a searchable cheatsheet of every action bound for the dashboard, mirroring the agent view's `ShortcutsHelp` modal.
    /// `Some` while the modal is open; input is routed to it before the dashboard's own handlers, and the renderer paints it on top of the row list.
    /// Cleared on close (Esc, `[✗]`, or the chrome's CloseRequested).
    pub shortcuts_modal: Option<Box<ShortcutsModalState>>,
    /// Which actions-row item holds the keyboard cursor, if any.
    /// `Some(NewAgent)` is the default target when no row is selected; Up-arrow from the first row, Esc deselect, and
    /// dashboard-open-without-prior-agent all land there.
    /// Mutually exclusive with every row/section cursor: at most one of `selected`, `selected_section`, `selected_idle_overflow`,
    /// and this is set (row churn can leave all four clear). Write it through the `focus_*` helpers so that invariant holds.
    pub actions_focus: Option<ActionsFocus>,
    /// Model chosen for the next agent spawned from the dispatch input, set by `/model <name> [effort]`
    /// (intercepted in `dispatch_dashboard_dispatch_slash`). `None` spawns on the default model. Sticky
    /// across dispatches; reset to `None` on every dashboard-open (alongside `pending_mode`).
    pub pending_model: Option<PendingDispatchModel>,
    /// Mode the next spawned agent starts in.
    /// Cycled with Shift+Tab and set by `/plan`.
    /// Sticky across dispatches; re-seeded from `app.default_yolo` on every dashboard-open (alongside `pending_model`).
    pub pending_mode: DashboardDispatchMode,
    /// Snapshot of the app-wide model catalog, seeded at dashboard-open so the session-less slash dropdown can suggest real model names for `/model`.
    /// Without this the dropdown would fall back to an empty `ModelState` and offer no completions.
    pub models: crate::acp::model_state::ModelState,
    /// Location picker modal: `Some` while open.
    pub location_picker: Option<LocationPickerState>,
    /// Hit area for the header's clickable location label.
    /// Painted by `render_header` and consumed by the mouse handler to open the location picker.
    /// `None` when the header is too narrow to paint it.
    pub location_hit: crate::app::agent_view::HitArea,
    /// Hit area for the header's promo upgrade CTA `[label]` button (a click dispatches `AnnouncementsOpenCta(Dashboard)`).
    /// `None` when no CTA is shown.
    pub upgrade_cta_hit: crate::app::agent_view::HitArea,
    /// A pinned (non-dismissible) promo CTA is live this frame (cached by `render_dashboard`); `Ctrl+O` opens it instead of falling through.
    pub pinned_upgrade_cta_live: bool,
    /// When `true`, agents dispatched from the dashboard are created in a fresh git worktree (rooted at
    /// the current cwd) instead of in the cwd directly: creating an agent first opens
    /// [`Self::worktree_dialog`] to collect a label.
    pub dispatch_worktree: bool,
    /// Whether the current working directory is inside a git repo. Worktrees require a git repo, so
    /// this gates the `Ctrl+W` worktree toggle and forces [`Self::dispatch_worktree`] off outside a
    /// repo (the dashboard is never in worktree mode in a non-git directory).
    pub cwd_has_git_ancestor: bool,
    /// Working directory new sessions dispatch from: a snapshot of `AppView::cwd`, synced on dashboard-open and on every location change.
    /// The header renders from this (not the process cwd) so it tracks a `/cd` even before `Effect::SetWorkingDir` lands, or if it fails.
    pub cwd: PathBuf,
    /// Worktree-label dialog: `Some` while the user is naming a worktree for a dashboard-dispatched agent.
    /// Reuses the welcome screen's [`NewWorktreeDialogState`](crate::app::app_view::NewWorktreeDialogState) widget; input is
    /// routed here and the renderer overlays it.
    pub worktree_dialog: Option<crate::app::app_view::NewWorktreeDialogState>,
    /// Prompt state stashed while [`Self::worktree_dialog`] is open.
    pub pending_worktree_prompt: Option<crate::views::prompt_widget::StashedPrompt>,
    /// Whether confirming the in-flight [`Self::worktree_dialog`] should open the new agent's detail
    /// view (`true`; the `[+ New Agent]` button and `Ctrl+S` "send and open") or stay on the dashboard
    /// (`false`; a plain `Enter` prompt-send).
    pub pending_worktree_attach: bool,
    /// Mirror of `AppView::voice_listening`, synced each frame so the dispatch box can show a record badge and stream the interim transcript while
    /// voice dictation targets the dashboard's new-agent input.
    pub voice_listening: bool,
    /// Mirror of `AppView::voice_interim`: the live partial transcript.
    pub voice_interim: Option<String>,
    /// Surface-local compose mode for dispatch and peek (not persisted; not shared with agent sessions).
    /// `/multiline` or Ctrl+M.
    pub multiline_mode: bool,
    pub(crate) preview_enabled: bool,
    /// `/usage` modal, hosted here because the dashboard has no agent to hang it on (session-less: no session id).
    /// Owns input while open; cleared on dashboard-open and on every overlay exit back to the list.
    pub usage_modal: Option<Box<crate::views::usage_modal::UsageInfoModalState>>,
}

/// Mode staged for the next agent the dashboard spawns.
/// Mirrors the agent view's Shift+Tab cycle (Normal → Plan → Auto → Always-Approve → Normal when Auto is enabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardDispatchMode {
    #[default]
    Normal,
    Plan,
    Auto,
    AlwaysApprove,
}

impl DashboardDispatchMode {
    /// Advance to the next mode in the Shift+Tab rotation.
    pub fn cycle(self, auto_mode_gate: bool) -> Self {
        match self {
            Self::Normal => Self::Plan,
            Self::Plan if auto_mode_gate => Self::Auto,
            Self::Plan | Self::Auto => Self::AlwaysApprove,
            Self::AlwaysApprove => Self::Normal,
        }
    }
}

/// A model (and optional reasoning effort) staged for the next agent the dashboard spawns.
/// `display` is the human-readable model name, stored so the renderer can show the indicator without a live `ModelState`.
#[derive(Debug, Clone)]
pub struct PendingDispatchModel {
    pub id: agent_client_protocol::ModelId,
    pub effort: Option<xai_grok_shell::sampling::types::ReasoningEffort>,
    pub display: String,
}

/// No `Debug` / `Clone` derive; `ShortcutsHelpEntry` lacks both, and this state is owned in-place
/// by `DashboardState` without cloning anywhere.
pub struct ShortcutsModalState {
    pub entries: Vec<crate::views::shortcuts_help::ShortcutsHelpEntry>,
    pub state: crate::views::picker::PickerState,
    pub window: crate::views::modal_window::ModalWindowState,
    pub filter_active: bool,
    pub collapsed_sections: std::collections::HashSet<usize>,
    pub expanded_ids: std::collections::HashSet<crate::views::shortcuts_help::ExpandKey>,
    pub mode: crate::views::shortcuts_help::ShortcutsHelpMode,
}

/// In-progress rename for `Ctrl+R`.
#[derive(Debug, Clone)]
pub struct RenameDraft {
    pub row: DashboardRowId,
    editor: LineEditor,
}

impl RenameDraft {
    pub fn new(row: DashboardRowId, text: impl Into<String>) -> Self {
        let mut draft = Self {
            row,
            editor: LineEditor::default(),
        };
        draft.set_text(text);
        draft
    }

    pub fn text(&self) -> &str {
        self.editor.text()
    }

    pub fn cursor_byte(&self) -> usize {
        self.editor.cursor_byte()
    }

    pub(crate) fn viewport(&self, width: usize) -> xai_ratatui_textarea::SingleLineViewport {
        self.editor.viewport(width)
    }

    pub(crate) fn set_text(&mut self, text: impl Into<String>) {
        // The cap runs before the tag pass, so a cut can never leave half a flag
        let capped: String = text
            .into()
            .chars()
            .filter(|character| rename_wire_character_allowed(*character))
            .take(MAX_RENAME_SCALARS)
            .collect();
        self.editor.set_text(strip_loose_tags(&capped));
    }
}

fn rename_character_allowed(character: char) -> bool {
    !crate::render::line_utils::is_unsafe_display_char(character)
}

fn rename_wire_character_allowed(character: char) -> bool {
    // Preserve an existing emoji ZWJ or flag tag sequence; interactive inserts still reject format chars.
    matches!(character, '\u{200d}' | '\u{e0020}'..='\u{e007f}')
        || rename_character_allowed(character)
}

/// Keeps tags only in a subdivision flag (black flag, 1 to 7 tag letters or digits, cancel tag); others hide text
fn strip_loose_tags(text: &str) -> String {
    let is_tag = |c: char| ('\u{e0020}'..='\u{e007f}').contains(&c);
    let is_flag_tag = |c: char| matches!(c, '\u{e0030}'..='\u{e0039}' | '\u{e0061}'..='\u{e007a}');
    let chars: Vec<char> = text.chars().collect();
    let mut kept = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(&character) = chars.get(at) {
        at += 1;
        if is_tag(character) {
            continue;
        }

        kept.push(character);
        if character != '\u{1f3f4}' {
            continue;
        }

        let run: Vec<char> = chars
            .iter()
            .skip(at)
            .take_while(|&&c| is_tag(c))
            .copied()
            .collect();
        let valid = matches!(run.split_last(), Some((&'\u{e007f}', letters))
            if (1..=7).contains(&letters.len()) && letters.iter().all(|&c| is_flag_tag(c)));
        if valid {
            kept.extend(&run);
        }
        at += run.len();
    }
    kept
}

/// One selectable directory in the location picker (see [`LocationPickerState`]).
#[derive(Debug, Clone)]
pub struct LocationCandidate {
    pub path: PathBuf,
    pub label: String,
    pub detail: String,
    pub worktree: Option<String>,
}

/// Max directory entries listed per parent (bounds the cost of a `readdir` on a huge directory) and max rows shown to the picker.
const LOCATION_DIR_LISTING_CAP: usize = 1000;
const LOCATION_VISIBLE_CAP: usize = 200;

/// State for the dashboard's location picker modal (change the directory new sessions spawn in).
pub struct LocationPickerState {
    pub picker: crate::views::picker::PickerState,
    pub window: crate::views::modal_window::ModalWindowState,
    /// Static suggestions shown when the query isn't a path: current cwd first, then recent project dirs.
    pub recents: Vec<LocationCandidate>,
    /// Base directory for resolving relative typed paths (the pager cwd at open time).
    pub base_cwd: PathBuf,
    /// Index from worktree root path to label, built once at open.
    /// Used to tag recents and directory suggestions that are managed worktrees.
    worktrees: std::collections::HashMap<PathBuf, String>,
    /// Cached subdirectories of the current path-mode parent.
    dir_listing: Vec<LocationCandidate>,
    /// The parent directory [`Self::dir_listing`] was read from.
    /// Used to skip the `readdir` when only the final (partial) segment changes.
    dir_listing_parent: Option<PathBuf>,
    /// Content-row hit areas from the last render, for mouse click / hover.
    /// `None` until the modal renders once.
    pub content_hits: Option<crate::views::picker::PickerContentHitAreas>,
    /// Inline error (e.g. "Not a directory") shown under the title when a chosen path fails to resolve.
    /// Cleared when the modal re-opens.
    pub error: Option<String>,
    /// When `true`, applying the chosen location also arms worktree mode on the dashboard (`DashboardState::dispatch_worktree`), so the next
    /// dispatched agent spawns in a fresh worktree.
    /// Toggled by the path-row "worktree" button; seeded from the dashboard flag on open.
    pub worktree_mode: bool,
    /// Hit area (rect and hover) of the path-row "worktree" toggle button.
    /// The rect is set during render (cleared when the button is hidden; modal too narrow, or the target isn't a repo); `hovered` is driven by the
    /// modal mouse handler so the button can brighten on hover.
    pub worktree_hit: crate::app::agent_view::HitArea,
    /// Memoized git-repo check for the worktree toggle: `(dir, is_repo)`.
    /// Avoids re-`stat`ing on every render frame while the selection / query (and thus the target directory) is unchanged.
    worktree_repo_cache: Option<(PathBuf, bool)>,
}

impl LocationPickerState {
    /// Build a fresh picker over the static `recents` list, resolving relative typed paths against `base_cwd`.
    /// `worktrees` is the root-path-to-label index used to tag worktree directories.
    /// The search field is active so the cursor shows immediately and a path can be typed.
    pub fn new(
        recents: Vec<LocationCandidate>,
        base_cwd: PathBuf,
        worktrees: std::collections::HashMap<PathBuf, String>,
    ) -> Self {
        let picker = crate::views::picker::PickerState::input_active();
        Self {
            picker,
            window: crate::views::modal_window::ModalWindowState::new(),
            recents,
            base_cwd,
            worktrees,
            dir_listing: Vec::new(),
            dir_listing_parent: None,
            content_hits: None,
            error: None,
            worktree_mode: false,
            worktree_hit: crate::app::agent_view::HitArea::default(),
            worktree_repo_cache: None,
        }
    }

    /// Whether `dir` is inside a git repo (worktrees require one), memoized so navigating the list doesn't re-`stat` on every render frame.
    pub fn target_is_repo(&mut self, dir: &Path) -> bool {
        if let Some((cached, is_repo)) = &self.worktree_repo_cache
            && cached == dir
        {
            return *is_repo;
        }
        let is_repo = dir.ancestors().any(|p| p.join(".git").exists());
        self.worktree_repo_cache = Some((dir.to_path_buf(), is_repo));
        is_repo
    }

    /// Whether the current query should be treated as a filesystem path (directory completion) rather than a fuzzy filter over recents.
    pub fn query_is_path(&self) -> bool {
        let q = self.picker.query();
        q.starts_with('/')
            || q.starts_with('~')
            || q.contains('/')
            // Windows: native absolute paths (`C:\…`) and backslash separators
            // Gated so a literal backslash in a Unix filename never forces path mode on non-Windows hosts
            || (cfg!(windows) && (q.contains('\\') || has_windows_drive_prefix(q)))
    }

    /// Split a path-mode query into the `(parent_dir, partial_name)` to complete: everything up to the
    /// last separator resolves to a directory, and the trailing segment is the prefix to match.
    fn path_query_parts(&self) -> (PathBuf, String) {
        let q = self.picker.query();
        // Last path separator: `/` always; `\` additionally on Windows.
        let sep = match (q.rfind('/'), cfg!(windows).then(|| q.rfind('\\')).flatten()) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        match sep {
            Some(i) => {
                let parent = resolve_dir_prefix(q.get(..=i).unwrap_or(q), &self.base_cwd);
                (parent, q.get(i + 1..).unwrap_or("").to_owned())
            }
            // No separator: a bare `~` (or `~name`) lists home; on Windows a bare drive (`C:`) lists that drive's root
            None => {
                if cfg!(windows) && has_windows_drive_prefix(q) && q.len() == 2 {
                    (PathBuf::from(format!("{q}\\")), String::new())
                } else {
                    let home = xai_dirs::home_dir().unwrap_or_else(|| self.base_cwd.clone());
                    (home, q.trim_start_matches('~').to_string())
                }
            }
        }
    }

    /// Re-`readdir` the path-mode parent when it changes.
    /// Cheap no-op when the query isn't a path or the parent is unchanged (typing within a directory only re-filters the cached listing).
    pub fn refresh_suggestions(&mut self) {
        if !self.query_is_path() {
            if self.dir_listing_parent.is_some() {
                self.dir_listing.clear();
                self.dir_listing_parent = None;
            }
            return;
        }
        let (parent, _partial) = self.path_query_parts();
        if self.dir_listing_parent.as_deref() == Some(parent.as_path()) {
            return;
        }
        self.dir_listing = read_subdirs(&parent, &self.worktrees);
        self.dir_listing_parent = Some(parent);
        self.picker.selected = 0;
        self.picker.scroll_offset = None;
    }

    /// The effective list shown and selected from, given the current query. In path mode, the cached
    /// subdirs prefix-matched against the partial (dot-directories hidden unless the partial starts
    /// with `.`); in recents mode, the static list fuzzy-filtered by substring.
    pub fn visible_candidates(&self) -> Vec<LocationCandidate> {
        if self.query_is_path() {
            let (_parent, partial) = self.path_query_parts();
            let pl = partial.to_lowercase();
            let want_hidden = partial.starts_with('.');
            self.dir_listing
                .iter()
                .filter(|c| {
                    if !want_hidden && c.label.starts_with('.') {
                        return false;
                    }
                    pl.is_empty() || c.label.to_lowercase().starts_with(&pl)
                })
                .take(LOCATION_VISIBLE_CAP)
                .cloned()
                .collect()
        } else {
            let q = self.picker.query().trim().to_lowercase();
            self.recents
                .iter()
                .filter(|c| {
                    q.is_empty()
                        || c.label.to_lowercase().contains(&q)
                        || c.detail.to_lowercase().contains(&q)
                        || c.path.to_string_lossy().to_lowercase().contains(&q)
                })
                .take(LOCATION_VISIBLE_CAP)
                .cloned()
                .collect()
        }
    }

    /// Resolve the path to apply on Enter: the selected visible row, else the raw typed
    /// query (so a path with no matching suggestion still navigates and validates downstream).
    /// `None` when nothing applies.
    pub fn chosen_input(&self) -> Option<String> {
        let visible = self.visible_candidates();
        if let Some(c) = visible.get(self.picker.selected) {
            return Some(c.path.to_string_lossy().into_owned());
        }
        let q = self.picker.query().trim();
        if !q.is_empty() {
            return Some(q.to_string());
        }
        None
    }
}

/// `true` when `s` starts with a Windows drive prefix like `C:`.
/// Used only under `cfg!(windows)` to route native absolute paths into path mode.
fn has_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    matches!(b, [drive, b':', ..] if drive.is_ascii_alphabetic())
}

/// Resolve a path-prefix ending in a separator (e.g. `~/src/`, `/etc/`, `../`, or on Windows `C:\Users\`) to an absolute directory.
/// `~` expands to home; relative prefixes join `base`.
fn resolve_dir_prefix(prefix: &str, base: &Path) -> PathBuf {
    // Strip trailing separators; `/` always, `\` additionally on Windows
    let trimmed = if cfg!(windows) {
        prefix.trim_end_matches(['/', '\\'])
    } else {
        prefix.trim_end_matches('/')
    };
    if prefix.starts_with('/') {
        if trimmed.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(trimmed)
        }
    } else if cfg!(windows) && Path::new(prefix).is_absolute() {
        // Windows drive-absolute (`C:\…`) or UNC
        // Keep the root separator for a bare drive (`C:\` trims to `C:`, which is drive-RELATIVE without it)
        if has_windows_drive_prefix(trimmed) && trimmed.len() == 2 {
            PathBuf::from(format!("{trimmed}\\"))
        } else {
            PathBuf::from(trimmed)
        }
    } else if trimmed == "~" || prefix.starts_with("~/") {
        let rest = trimmed.trim_start_matches('~').trim_start_matches('/');
        let mut home = xai_dirs::home_dir().unwrap_or_else(|| base.to_path_buf());
        if !rest.is_empty() {
            home.push(rest);
        }
        home
    } else if trimmed.is_empty() {
        base.to_path_buf()
    } else {
        base.join(trimmed)
    }
}

/// List the immediate subdirectories of `parent` as location candidates, sorted case-insensitively
/// by name and capped at [`LOCATION_DIR_LISTING_CAP`].
fn read_subdirs(
    parent: &Path,
    worktrees: &std::collections::HashMap<PathBuf, String>,
) -> Vec<LocationCandidate> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out: Vec<LocationCandidate> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // `path.is_dir()` follows symlinks so symlinked dirs are offered.
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Match the index's canonical keys; resolve symlinks on the entry itself (a lexical `parent_canon.join(name)` would not)
            let worktree = if worktrees.is_empty() {
                None
            } else {
                let canon = dunce::canonicalize(&path).unwrap_or_else(|_| path.clone());
                worktrees.get(&canon).cloned()
            };
            out.push(LocationCandidate {
                label: name,
                detail: crate::recent_dirs::display_path(&path),
                path,
                worktree,
            });
            if out.len() >= LOCATION_DIR_LISTING_CAP {
                break;
            }
        }
    }
    out.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    out
}

/// Per-call config for the location picker's shared-picker input handler.
/// Search is always active (no `/` to start), search is not disabled, and rows are flat (no expand / tabs / filter / action keys).
fn location_picker_config<'a>() -> crate::views::picker::PickerConfig<'a> {
    crate::views::picker::PickerConfig {
        title: None,
        show_search_hint: false,
        expandable: false,
        esc_clears_query: false,
        shortcuts: None,
        pending_hint: None,
        shortcuts_area: None,
        non_selectable: &[],
        non_selectable_clickable: &[],
        tabs: None,
        active_tab: 0,
        filter_label: None,
        filter_key_hint: None,
        filter_active: false,
        header_note: None,
        action_keys: &[],
        disable_search: false,
        compact_bottom_bar: false,
        search_only_on_slash: false,
        vim_normal_first: crate::appearance::cache::load_vim_mode(),
    }
}

/// Resolve session ids to live `DashboardRowId`s and back. Pin/reorder persistence keys are stable
/// session ids (not per-process `AgentId`), so a restart resolves them against the new process's
/// agents instead of attaching to whatever happens to have the same `AgentId(usize)`.
pub struct SessionIdResolver {
    /// Maps session_id to AgentId (top-level).
    top: std::collections::HashMap<String, crate::app::agent::AgentId>,
    /// Reverse: maps AgentId to session_id (for `to_persisted`).
    top_rev: std::collections::HashMap<crate::app::agent::AgentId, String>,
    workspace: std::collections::HashSet<String>,
}

impl SessionIdResolver {
    /// Resolve queries for a collided id therefore return the first-seen `AgentId`, which is
    /// deterministic given the `IndexMap` iteration order.
    pub fn from_agents(
        agents: &indexmap::IndexMap<crate::app::agent::AgentId, crate::app::agent_view::AgentView>,
    ) -> Self {
        Self::from_agents_and_workspace(agents, None)
    }

    pub(crate) fn from_agents_and_workspace(
        agents: &indexmap::IndexMap<crate::app::agent::AgentId, crate::app::agent_view::AgentView>,
        workspace: Option<&crate::app::workspace_layout::WorkspaceView>,
    ) -> Self {
        let mut top = std::collections::HashMap::new();
        let mut top_rev = std::collections::HashMap::new();
        for (id, agent) in agents {
            if let Some(sid) = agent.session.session_id.as_ref() {
                let sid_str = sid.0.to_string();
                if let Some(prev) = top.get(&sid_str) {
                    tracing::warn!(
                        session_id = %sid_str,
                        first = ?prev,
                        duplicate = ?id,
                        "SessionIdResolver: duplicate session_id; keeping first mapping"
                    );
                } else {
                    top.insert(sid_str.clone(), *id);
                    top_rev.insert(*id, sid_str);
                }
            }
        }
        let workspace = workspace
            .into_iter()
            .flat_map(|workspace| workspace.members.iter())
            .filter(|member| matches!(member.kind, xai_grok_dashboard_store::MemberKind::Build))
            .map(|member| member.session_id.to_string())
            .filter(|session_id| !top.contains_key(session_id))
            .collect();
        Self {
            top,
            top_rev,
            workspace,
        }
    }

    /// Empty resolver: used when no agents have been loaded yet.
    /// Resolves nothing, persists nothing.
    pub fn empty() -> Self {
        Self {
            top: std::collections::HashMap::new(),
            top_rev: std::collections::HashMap::new(),
            workspace: std::collections::HashSet::new(),
        }
    }

    pub fn resolve(&self, pid: &PersistedRowId) -> Option<DashboardRowId> {
        match pid {
            PersistedRowId::TopLevel { session_id } => self
                .top
                .get(session_id)
                .copied()
                .map(DashboardRowId::TopLevel)
                .or_else(|| {
                    self.workspace
                        .contains(session_id)
                        .then(|| DashboardRowId::Workspace {
                            session_id: session_id.clone(),
                        })
                }),
        }
    }

    pub fn to_persisted(&self, id: &DashboardRowId) -> Option<PersistedRowId> {
        match id {
            DashboardRowId::TopLevel(agent_id) => {
                self.top_rev
                    .get(agent_id)
                    .map(|sid| PersistedRowId::TopLevel {
                        session_id: sid.clone(),
                    })
            }
            DashboardRowId::Workspace { session_id } => Some(PersistedRowId::TopLevel {
                session_id: session_id.clone(),
            }),
            DashboardRowId::Roster { .. } => None,
        }
    }
}

impl Default for DashboardState {
    fn default() -> Self {
        Self::new()
    }
}

impl DashboardState {
    /// Construct an empty dashboard state.
    /// Persistence is applied via [`Self::apply_persisted`] right after `new()` at the open site.
    pub fn new() -> Self {
        // The dashboard is session-less: its dispatch input offers only pager-global slash commands (hide session-scoped ones such as /compact,
        // /fork, /rewind; they make no sense with no session)
        let mut dispatch = PromptWidget::new();
        dispatch.hide_session_scoped_commands();
        // The peek reply is a quick single-row input; compact mode lowers the `[Pasted: N lines]` chip threshold to 2 lines so multi-line pastes
        // fold instead of overflowing the row
        let mut peek_reply = PromptWidget::new();
        peek_reply.set_compact(true);
        Self {
            selected: None,
            hovered_row: None,
            selected_section: None,
            hovered_section: None,
            // The "Inactive" section (roster-only idle/dormant sessions owned by OTHER pager processes; see
            // `RowState::Inactive`) is background noise relative to the sessions you're actively cycling
            // between.
            collapsed_sections: std::iter::once(SectionKey::State(RowState::Inactive)).collect(),
            selected_idle_overflow: false,
            hovered_idle_overflow: false,
            idle_show_all: false,
            pinned: BTreeSet::new(),
            reorder: Vec::new(),
            grouping: Grouping::default(),
            workspace_grouping: None,
            filter: Filter::None,
            search_mode: false,
            dispatch,
            pending_effects: Vec::new(),
            paste_probe_in_flight: 0,
            deferred_dispatch_send: None,
            deferred_peek_send: None,
            last_send_at: None,
            peek: None,
            peek_viewport: None,
            peek_reply,
            peek_reply_rect: None,
            peek_reply_cwd: None,
            peek_reply_target_cwd: None,
            rename: None,
            error_toast: None,
            delete_confirm: None,
            workspace_membership_mode: false,
            selected_stop_action: None,
            spinner_tick: 0,
            painted_animations: PaintedAnimations::default(),
            row_rects: Vec::new(),
            row_delete_rects: Vec::new(),
            hovered_delete: None,
            conversation_row_ids: std::collections::HashSet::new(),
            section_rects: Vec::new(),
            idle_overflow_rect: None,
            last_area: Rect::default(),
            attached_agent: None,
            popup_close_rect: None,
            popup_outer_rect: None,
            new_agent_button_hit: crate::app::agent_view::HitArea::default(),
            open_session_button_hit: crate::app::agent_view::HitArea::default(),
            worktree_toggle_hit: crate::app::agent_view::HitArea::default(),
            slash_dropdown_items_area: None,
            slash_dropdown_hit: Default::default(),
            file_search_dropdown_items_area: None,
            list_focused: false,
            last_mouse_pos: None,
            last_click: None,
            last_prompt_click: None,
            peek_close_rect: None,
            dispatch_rect: None,
            viewport_offset: 0,
            manual_scroll_active: false,
            shortcuts_modal: None,
            pending_model: None,
            pending_mode: DashboardDispatchMode::Normal,
            models: crate::acp::model_state::ModelState::default(),
            location_picker: None,
            location_hit: crate::app::agent_view::HitArea::default(),
            upgrade_cta_hit: crate::app::agent_view::HitArea::default(),
            pinned_upgrade_cta_live: false,
            dispatch_worktree: false,
            cwd_has_git_ancestor: false,
            cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            worktree_dialog: None,
            pending_worktree_prompt: None,
            pending_worktree_attach: false,
            voice_listening: false,
            voice_interim: None,
            multiline_mode: false,
            preview_enabled: true,
            usage_modal: None,
            // Fresh dashboard with no rows seeded, so the `+ New Agent` button is the default cursor target
            // Open sites that want a specific row seeded call `focus_row` after construction, which clears this atomically
            actions_focus: Some(ActionsFocus::NewAgent),
        }
    }

    /// Adopt the shared slash MRU store (owned by `AppView`) into both the dispatch input and the peek-reply input so dashboard slash completion
    /// shares command recency with agent prompts.
    pub(crate) fn adopt_slash_mru(
        &mut self,
        mru: std::rc::Rc<std::cell::RefCell<crate::slash::mru::SlashMru>>,
    ) {
        self.dispatch.adopt_slash_mru(mru.clone());
        self.peek_reply.adopt_slash_mru(mru);
    }

    /// Adopt the shared per-command tag map (owned by `AppView`) into both the dispatch input and the peek-reply input so dashboard slash completion
    /// renders the same tags as agent prompts.
    pub(crate) fn adopt_command_tags(
        &mut self,
        command_tags: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, String>>>,
    ) {
        self.dispatch.adopt_command_tags(command_tags.clone());
        self.peek_reply.adopt_command_tags(command_tags);
    }

    pub(crate) fn set_screen_mode(&mut self, mode: crate::app::ScreenMode) {
        self.dispatch.set_screen_mode(mode);
        self.peek_reply.set_screen_mode(mode);
    }

    pub(crate) fn set_recap_visible(&mut self, visible: bool) {
        self.dispatch.set_recap_visible(visible);
        self.peek_reply.set_recap_visible(visible);
    }

    pub(crate) fn set_voice_visible(&mut self, visible: bool) {
        self.dispatch.set_voice_visible(visible);
        self.peek_reply.set_voice_visible(visible);
    }

    /// Gate `/auto` on both dashboard prompt registries (dispatch and peek reply).
    /// See [`crate::slash::SlashController::set_auto_mode_available`].
    pub(crate) fn set_auto_mode_available(&mut self, available: bool) {
        self.dispatch.set_auto_mode_available(available);
        self.peek_reply.set_auto_mode_available(available);
    }

    /// Replace the restricted slash-command deny list on both dashboard prompt registries (dispatch and peek reply).
    pub(crate) fn set_restricted_commands(&mut self, names: &[String]) {
        self.dispatch.set_restricted_commands(names);
        self.peek_reply.set_restricted_commands(names);
    }

    /// Prefix error text that has no glyph of its own. Messages that already
    /// carry a glyph should not go through this helper.
    pub(crate) fn set_error_toast(&mut self, msg: &str) {
        self.error_toast = Some(format!("{} {msg}", crate::glyphs::ballot_x()));
    }

    /// Forget header and actions-row click rects from the previous frame.
    /// Called once per frame before any renderer, so a rect never outlives its paint.
    /// `set(None)` keeps mouse-driven `hovered` flags.
    pub fn clear_chrome_hit_areas(&mut self) {
        self.location_hit.set(None);
        self.upgrade_cta_hit.set(None);
        self.new_agent_button_hit.set(None);
        self.open_session_button_hit.set(None);
        self.worktree_toggle_hit.set(None);
    }

    /// True when the actions row's `+ New Agent` button holds the cursor.
    pub fn new_agent_button_focused(&self) -> bool {
        self.actions_focus == Some(ActionsFocus::NewAgent)
    }

    /// True when the actions row's `Open Previous` button holds the cursor.
    pub fn open_session_button_focused(&self) -> bool {
        self.actions_focus == Some(ActionsFocus::OpenPrevious)
    }

    /// True when the actions row's `Worktree` toggle holds the cursor.
    pub fn worktree_toggle_focused(&self) -> bool {
        self.actions_focus == Some(ActionsFocus::Worktree)
    }

    /// Move the cursor onto an actions-row item.
    /// Clears any row/section selection so the "actions row focused means no row selected" invariant stays honoured.
    /// Idempotent; safe to call when the item is already focused.
    pub fn focus_action(&mut self, item: ActionsFocus) {
        self.actions_focus = Some(item);
        self.selected = None;
        self.selected_section = None;
        self.selected_idle_overflow = false;
        self.delete_confirm = None;
    }

    /// Focus the actions row's `+ New Agent` button.
    pub fn focus_new_agent_button(&mut self) {
        self.focus_action(ActionsFocus::NewAgent);
    }

    pub fn focus_open_session_button(&mut self) {
        self.focus_action(ActionsFocus::OpenPrevious);
    }

    /// The painted actions-row item one step left or right of the focused one; `None` at either end (no wrap) or when the actions
    /// row has no focus. See [`ActionsFocus::neighbour`].
    fn actions_neighbour(&self, step: Step) -> Option<ActionsFocus> {
        self.actions_focus?.neighbour(self, step)
    }

    /// What a click (or Enter) on the focused actions-row item does; `None` when no item holds the cursor.
    /// `+ New Agent` with a typed draft is the caller's business: the list-focused Enter path sends the draft instead.
    pub(crate) fn focused_action_click(&self) -> Option<Action> {
        Some(match self.actions_focus? {
            ActionsFocus::NewAgent => Action::DashboardCreateNewAgentWithDetail,
            ActionsFocus::OpenPrevious => Action::ShowSessionPicker,
            ActionsFocus::Worktree => Action::DashboardToggleWorktree,
        })
    }

    /// The footer label for Enter on the focused actions-row item.
    /// `+ New Agent` with a typed draft sends it rather than creating an empty session, and the label says so.
    pub(crate) fn focused_action_label(&self) -> Option<&'static str> {
        Some(match self.actions_focus? {
            ActionsFocus::NewAgent if self.focused_new_agent_sends_draft() => "send",
            ActionsFocus::NewAgent => "create",
            ActionsFocus::OpenPrevious => "open previous",
            ActionsFocus::Worktree if self.worktree_armed() => "disable worktree",
            ActionsFocus::Worktree => "enable worktree",
        })
    }

    /// True when Enter on the focused `+ New Agent` would send the typed draft instead of creating an empty session.
    pub(crate) fn focused_new_agent_sends_draft(&self) -> bool {
        self.new_agent_button_focused() && !self.dispatch.text().trim().is_empty()
    }

    /// Search mode treats an empty buffer as a filter query, so these keys stay with the caret.
    fn list_keys_active(&self) -> bool {
        self.list_focused || (self.dispatch.text().is_empty() && !self.search_mode)
    }

    /// Whether the next dispatch goes into a fresh git worktree: the mode is on and the cwd is a git repo, so it can take effect.
    /// The actions row's labels and the footer's Enter hint both read this so they cannot drift apart.
    pub(crate) fn worktree_armed(&self) -> bool {
        self.dispatch_worktree && self.cwd_has_git_ancestor
    }

    /// Focus the row identified by `id`. Clears the actions-row cursor so the cursor states stay
    /// mutually exclusive. Any caller that mutates `selected` directly bypasses this helper
    /// at its own risk; the invariant only holds when both fields are written through here.
    pub fn focus_row(&mut self, id: DashboardRowId) {
        if self
            .delete_confirm
            .as_ref()
            .is_some_and(|(armed, _)| armed != &id)
        {
            self.delete_confirm = None;
        }
        self.selected = Some(id);
        self.actions_focus = None;
        self.selected_section = None;
        self.selected_idle_overflow = false;
    }

    /// Follow session overlay attach from `previous` to `new_id` when attach already names `previous`.
    /// No-op otherwise so overlay chrome is never invented.
    /// Keeps row focus aligned with attach.
    pub fn repoint_attach_if_on(&mut self, previous: AgentId, new_id: AgentId) {
        if self.attached_agent == Some(previous) {
            self.attached_agent = Some(new_id);
            self.focus_row(DashboardRowId::TopLevel(new_id));
        }
    }

    /// Focus the section header identified by `key`; the third cursor target alongside rows and the `+ New Agent` button.
    /// Clears the row selection and button focus so exactly one cursor is active.
    pub fn focus_section(&mut self, key: SectionKey) {
        self.selected_section = Some(key);
        self.selected = None;
        self.actions_focus = None;
        self.selected_idle_overflow = false;
        self.delete_confirm = None;
    }

    /// Focus the Idle group's "N more" overflow toggle; the fourth cursor target.
    /// Clears the other three so exactly one cursor is active.
    pub fn focus_idle_overflow(&mut self) {
        self.selected_idle_overflow = true;
        self.selected = None;
        self.selected_section = None;
        self.actions_focus = None;
        self.delete_confirm = None;
    }

    pub(in crate::views::dashboard) fn set_list_focused(&mut self, focused: bool) {
        self.list_focused = focused;
        if !focused {
            self.delete_confirm = None;
        }
    }

    /// The armed row while its [`CONFIRM_WINDOW`] is still live, clearing an expired arm as a side effect.
    /// The accessor the dispatcher and mouse handler share so "armed on screen" and "armed for delete" never diverge.
    pub fn armed_delete_row(&mut self) -> Option<DashboardRowId> {
        match &self.delete_confirm {
            Some((id, at)) if at.elapsed() < CONFIRM_WINDOW => Some(id.clone()),
            Some(_) => {
                self.delete_confirm = None;
                None
            }
            None => None,
        }
    }

    /// Read-only counterpart of [`Self::armed_delete_row`] for the renderer (does not clear an expired arm).
    pub fn armed_delete_row_ref(&self) -> Option<&DashboardRowId> {
        self.delete_confirm
            .as_ref()
            .filter(|(_, at)| at.elapsed() < CONFIRM_WINDOW)
            .map(|(id, _)| id)
    }

    pub fn arm_delete(&mut self, id: DashboardRowId) {
        self.delete_confirm = Some((id, Instant::now()));
    }

    /// Whether `id` is a chat-conversation roster row, which the dashboard can't delete yet (see [`Self::conversation_row_ids`]).
    pub fn row_is_conversation(&self, id: &DashboardRowId) -> bool {
        matches!(id, DashboardRowId::Roster { session_id }
            if self.conversation_row_ids.contains(session_id))
    }

    /// Enforce the invariant that a delete arm belongs to the selected row.
    /// Selection changes routed through the focus helpers already disarm, but `reanchor_selection` / `gc_stale_refs` can drop or move `selected`
    /// directly; without this a stale arm would let a later `y` delete a row that is no longer selected.
    fn sync_delete_confirm_to_selection(&mut self) {
        if let Some((armed, _)) = self.delete_confirm.as_ref()
            && self.selected.as_ref() != Some(armed)
        {
            self.delete_confirm = None;
        }
    }

    /// Toggle whether the Idle group shows every agent (`true`) or caps to the recent ones with the rest folded behind the overflow row (`false`).
    /// In-memory only; resets to capped on the next pager start.
    /// Mirrors the in-memory lifetime of section collapse.
    pub fn toggle_idle_show_all(&mut self) {
        self.idle_show_all = !self.idle_show_all;
    }

    /// Whether `key`'s section is currently collapsed (its rows hidden).
    pub fn is_section_collapsed(&self, key: SectionKey) -> bool {
        self.collapsed_sections.contains(&key)
    }

    /// Collapse (`true`) or expand (`false`) the section identified by `key`.
    /// Idempotent.
    /// Shared by the keyboard (Left/Right on a selected header) and the mouse (click on a header).
    pub fn set_section_collapsed(&mut self, key: SectionKey, collapsed: bool) {
        if collapsed {
            self.collapsed_sections.insert(key);
        } else {
            self.collapsed_sections.remove(&key);
        }
    }

    /// Toggle the collapsed state of the section identified by `key`.
    pub fn toggle_section(&mut self, key: SectionKey) {
        if !self.collapsed_sections.remove(&key) {
            self.collapsed_sections.insert(key);
        }
    }

    /// Construct from persisted state, resolving session-id keys to live `DashboardRowId`s via the given resolver.
    /// Unresolvable ids (sessions that have closed, or never existed) are dropped.
    pub fn from_persisted(p: &PersistedDashboard, resolver: &SessionIdResolver) -> Self {
        let mut s = Self::new();
        s.apply_persisted(p, resolver);
        s
    }

    pub(crate) fn apply_persisted(&mut self, p: &PersistedDashboard, resolver: &SessionIdResolver) {
        self.grouping = p.grouping;
        self.pinned = p
            .pinned
            .iter()
            .filter_map(|pid| resolver.resolve(pid))
            .collect();
        self.reorder = p
            .reorder
            .iter()
            .filter_map(|pid| resolver.resolve(pid))
            .collect();
    }

    /// Snapshot back to a persistable form.
    /// Top-level rows whose underlying agent does not yet have a `session_id` are dropped (they can't be persisted yet; but they'll remain in the
    /// in-memory state for the rest of this process lifetime).
    pub fn to_persisted(&self, enabled: bool, resolver: &SessionIdResolver) -> PersistedDashboard {
        PersistedDashboard {
            enabled,
            grouping: self.grouping,
            pinned: self
                .pinned
                .iter()
                .filter_map(|id| resolver.to_persisted(id))
                .collect(),
            reorder: self
                .reorder
                .iter()
                .filter_map(|id| resolver.to_persisted(id))
                .collect(),
        }
    }

    pub fn rebind_workspace_identities(
        &mut self,
        old: &SessionIdResolver,
        new: &SessionIdResolver,
        agents: &mut indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
    ) {
        let rebind = |id: &DashboardRowId| match old.to_persisted(id) {
            Some(persisted) => new.resolve(&persisted),
            None => Some(id.clone()),
        };

        if let Some(selected) = self.selected.as_ref()
            && let Some(rebound) = rebind(selected)
        {
            self.selected = Some(rebound);
        }
        self.hovered_row = self.hovered_row.as_ref().and_then(&rebind);
        self.hovered_delete = self.hovered_delete.as_ref().and_then(&rebind);
        self.last_click = self
            .last_click
            .take()
            .and_then(|(row, at)| rebind(&row).map(|row| (row, at)));
        self.delete_confirm = self
            .delete_confirm
            .take()
            .and_then(|(row, at)| rebind(&row).map(|row| (row, at)));

        if let Some(rename) = self.rename.as_mut() {
            match rebind(&rename.row) {
                Some(row) if !row.is_workspace() => rename.row = row,
                _ => self.rename = None,
            }
        }
        let peek_row = self.peek.as_ref().map(|peek| peek.row.clone());
        if let Some(peek_row) = peek_row {
            match rebind(&peek_row) {
                Some(row) if !row.is_workspace() => {
                    if let Some(peek) = self.peek.as_mut() {
                        peek.row = row.clone();
                    }
                    if let Some(lease) = self.peek_viewport.as_mut() {
                        lease.row = row;
                    }
                }
                _ => {
                    self.restore_peek_viewport(agents);
                    self.set_peek(None);
                }
            }
        }
    }

    pub fn prepare_agent_unbind(
        &mut self,
        agent_ids: &std::collections::HashSet<AgentId>,
        agents: &mut indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
    ) {
        let targets_agent = |row: &DashboardRowId| {
            agent_ids
                .iter()
                .any(|agent_id| row.is_owned_by_agent(*agent_id))
        };
        if self
            .rename
            .as_ref()
            .is_some_and(|rename| targets_agent(&rename.row))
        {
            self.rename = None;
        }
        if self
            .peek
            .as_ref()
            .is_some_and(|peek| targets_agent(&peek.row))
            || self
                .peek_viewport
                .as_ref()
                .is_some_and(|lease| targets_agent(&lease.row))
        {
            self.restore_peek_viewport(agents);
            self.set_peek(None);
        }
    }

    pub fn reconcile_visible_rows(
        &mut self,
        before: &[Focusable],
        after: &[Focusable],
        agents: &mut indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
    ) {
        let after_rows = after
            .iter()
            .filter_map(|focusable| match focusable {
                Focusable::Row(id) => Some(id.clone()),
                Focusable::Section(_) | Focusable::IdleOverflow => None,
            })
            .collect::<std::collections::HashSet<_>>();
        let row_survives = |row: &DashboardRowId| after_rows.contains(row);

        if self
            .rename
            .as_ref()
            .is_some_and(|rename| !row_survives(&rename.row))
        {
            self.rename = None;
        }
        if self
            .peek
            .as_ref()
            .is_some_and(|peek| !row_survives(&peek.row))
        {
            self.restore_peek_viewport(agents);
            self.set_peek(None);
        }
        if self
            .hovered_row
            .as_ref()
            .is_some_and(|row| !row_survives(row))
        {
            self.hovered_row = None;
        }
        if self
            .hovered_delete
            .as_ref()
            .is_some_and(|row| !row_survives(row))
        {
            self.hovered_delete = None;
        }
        if self
            .last_click
            .as_ref()
            .is_some_and(|(row, _)| !row_survives(row))
        {
            self.last_click = None;
        }
        if self
            .delete_confirm
            .as_ref()
            .is_some_and(|(row, _)| !row_survives(row))
        {
            self.delete_confirm = None;
        }

        let Some(selected) = self.selected.clone() else {
            return;
        };
        if row_survives(&selected) {
            return;
        }
        let replacement = before
            .iter()
            .position(|focusable| matches!(focusable, Focusable::Row(id) if id == &selected))
            .and_then(|index| {
                before
                    .get(index + 1..)
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|focusable| match focusable {
                        Focusable::Row(id) if row_survives(id) => Some(id.clone()),
                        Focusable::Row(_) | Focusable::Section(_) | Focusable::IdleOverflow => None,
                    })
                    .next()
                    .or_else(|| {
                        before
                            .get(..index)
                            .unwrap_or(&[])
                            .iter()
                            .rev()
                            .find_map(|focusable| match focusable {
                                Focusable::Row(id) if row_survives(id) => Some(id.clone()),
                                Focusable::Row(_)
                                | Focusable::Section(_)
                                | Focusable::IdleOverflow => None,
                            })
                    })
            });
        match replacement {
            Some(row) => self.focus_row(row),
            None => self.focus_new_agent_button(),
        }
        self.clear_manual_scroll();
    }

    /// Garbage-collect stale row ids from `pinned` / `reorder`. Called on dashboard open: any persisted
    /// id whose underlying agent no longer exists is silently dropped (e.g. a pinned row whose
    /// agent was deleted).
    pub fn gc_stale_refs(&mut self, alive: &dyn Fn(&DashboardRowId) -> bool) {
        self.pinned.retain(|id| alive(id));
        self.reorder.retain(|id| alive(id));
        if let Some(rn) = self.rename.as_ref()
            && !alive(&rn.row)
        {
            self.rename = None;
        }
        if let Some(sel) = self.selected.as_ref()
            && !alive(sel)
        {
            self.selected = None;
        }
        if let Some(p) = self.peek.as_ref()
            && !alive(&p.row)
        {
            self.set_peek(None);
        }
        if let Some(h) = self.hovered_row.as_ref()
            && !alive(h)
        {
            self.hovered_row = None;
        }
        if let Some((id, _)) = self.last_click.as_ref()
            && !alive(id)
        {
            self.last_click = None;
        }
        // `attached_agent` is keyed by `AgentId`, not `DashboardRowId`, so we
        // build the equivalent `DashboardRowId::TopLevel` and probe `alive`
        // Clears the popup gracefully when the underlying session was closed outside the dashboard (e.g. via another surface).
        if let Some(agent_id) = self.attached_agent
            && !alive(&DashboardRowId::TopLevel(agent_id))
        {
            // close_popup() also clears `popup_close_rect` / `popup_outer_rect` so the invariant
            // (a `None` attached_agent means `None` hit rects) holds at every close site, not just here
            self.close_popup();
        }
        self.sync_delete_confirm_to_selection();
    }

    /// Switch grouping (`Ctrl+G`).
    pub fn toggle_grouping(&mut self) {
        self.set_grouping(self.grouping.toggled());
    }

    pub(crate) fn set_grouping(&mut self, grouping: Grouping) {
        if self.grouping == grouping {
            return;
        }
        self.grouping = grouping;
        self.repair_grouping_change(grouping);
    }

    pub(crate) fn observe_workspace_grouping(&mut self, grouping: Grouping) {
        if self.workspace_grouping == Some(grouping) {
            return;
        }
        self.workspace_grouping = Some(grouping);
        self.repair_grouping_change(grouping);
    }

    pub(crate) fn clear_workspace_grouping(&mut self) {
        self.workspace_grouping = None;
    }

    fn repair_grouping_change(&mut self, grouping: Grouping) {
        // Section-header cursors are invalid outside State grouping.
        if self.selected_section.is_some() && !matches!(grouping, Grouping::State) {
            self.focus_new_agent_button();
        }
        // Re-engage selection follow; a grouping switch reshuffles the visible row order, so the user's prior manual-scroll position no longer
        // points at the same content
        self.clear_manual_scroll();
    }

    /// Toggle pin on the selected row.
    /// Returns the toggled id, or `None` if no row is selected.
    pub fn toggle_pin_selected(&mut self) -> Option<DashboardRowId> {
        let id = self.selected.clone()?;
        if !self.pinned.remove(&id) {
            self.pinned.insert(id.clone());
        }
        Some(id)
    }

    /// Forward a scroll event from the app-level mouse pipeline. Mouse wheel is decoupled from the
    /// selected row: scrolling only moves the viewport, leaving `selected` alone.
    pub fn handle_scroll(&mut self, lines: i32) {
        if lines == 0 {
            return;
        }
        self.manual_scroll_active = true;
        if lines > 0 {
            self.viewport_offset = self.viewport_offset.saturating_add(lines as usize);
        } else {
            self.viewport_offset = self.viewport_offset.saturating_sub((-lines) as usize);
        }
    }

    /// Re-engage selection-driven viewport tracking. Called by any path that owns selection (arrow
    /// keys, dispatcher-side `DashboardSelect*`, row click, filter / grouping change) so the next
    /// render snaps the viewport back to the selected row. No-op when the flag is already clear.
    pub fn clear_manual_scroll(&mut self) {
        self.manual_scroll_active = false;
    }

    /// Clamp `viewport_offset` so that `selected_line_idx` (if any) stays within the visible
    /// `viewport_h` window. The renderer is factored for testability; it is not strictly read-only.
    pub fn clamp_viewport(
        &mut self,
        selected_line: Option<usize>,
        viewport_h: usize,
        total_lines: usize,
    ) -> usize {
        let mut offset = self.viewport_offset;
        if !self.manual_scroll_active
            && let Some(sel_idx) = selected_line
            && viewport_h > 0
        {
            if sel_idx < offset {
                offset = sel_idx;
            } else if sel_idx >= offset + viewport_h {
                offset = sel_idx + 1 - viewport_h;
            }
        }
        let max_offset = total_lines.saturating_sub(viewport_h);
        if offset > max_offset {
            offset = max_offset;
        }
        self.viewport_offset = offset;
        offset
    }

    /// Set the peek panel, enforcing the "`peek_close_rect` is None whenever `peek` is None" invariant.
    /// Every site that toggles `peek` now goes through this helper so the close-rect can't be left
    /// stale.
    pub fn set_peek(&mut self, peek: Option<PeekPanelState>) {
        if peek.is_none() {
            self.peek_close_rect = None;
            self.peek_reply_rect = None;
        }
        let row_changed = peek.as_ref().map(|p| &p.row) != self.peek.as_ref().map(|p| &p.row);
        if row_changed {
            self.clear_peek_reply();
            self.deferred_peek_send = None;
        }
        self.peek = peek;
    }

    pub fn restore_peek_viewport(
        &mut self,
        agents: &mut indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
    ) {
        let Some(lease) = self.peek_viewport.take() else {
            return;
        };
        let Some(sb) = scrollback_mut_for_row(&lease.row, agents) else {
            return;
        };
        let page_flip = lease.page_flip_entry;
        let w = lease.snapshot.last_width;
        let h = lease.snapshot.viewport_height;
        sb.restore_viewport_snapshot(lease.snapshot);
        if let Some(entry_id) = page_flip
            && let Some(idx) = sb.index_of_id(entry_id)
        {
            if w > 0 && h > 0 {
                sb.prepare_layout(w, h);
            }
            sb.set_selected(Some(idx));
            sb.page_flip_to_entry(idx);
        }
    }

    pub fn begin_peek_viewport(
        &mut self,
        row: DashboardRowId,
        agents: &mut indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
    ) {
        if self
            .peek_viewport
            .as_ref()
            .is_some_and(|lease| lease.row == row)
        {
            return;
        }
        self.restore_peek_viewport(agents);
        let Some(sb) = scrollback_mut_for_row(&row, agents) else {
            return;
        };
        let snapshot = sb.capture_viewport_snapshot();
        sb.set_view_mode(crate::scrollback::state::ViewMode::AllTurns);
        sb.enable_follow_mode();
        self.peek_viewport = Some(PeekViewportLease {
            row,
            snapshot,
            page_flip_entry: None,
        });
    }

    pub(crate) fn note_page_flip_for_lease(
        &mut self,
        agent_id: AgentId,
        entry_id: crate::scrollback::EntryId,
        agents: &indexmap::IndexMap<AgentId, crate::app::agent_view::AgentView>,
    ) {
        let Some(lease) = self.peek_viewport.as_mut() else {
            return;
        };
        if !lease.row.matches_top_level_agent(agent_id) {
            return;
        }
        let Some(sb) = agents.get(&agent_id).map(|agent| &agent.scrollback) else {
            return;
        };
        if sb.index_of_id(entry_id).is_none() {
            return;
        }
        if !sb.is_follow_preserve_scroll() {
            return;
        }
        lease.page_flip_entry = Some(entry_id);
    }

    /// Clear the peek reply draft AND its undo history.
    pub(crate) fn clear_peek_reply(&mut self) {
        self.peek_reply.set_text("");
        self.peek_reply.clear_history();
        self.last_prompt_click = None;
    }

    /// Record the peeked agent's working directory so the reply's `@` picker can later resolve `@paths` against it.
    /// Called by the render pass (the only place with the agents map); the actual `retarget` is deferred to [`Self::ensure_peek_reply_cwd`].
    pub(crate) fn set_peek_reply_target_cwd(&mut self, cwd: Option<PathBuf>) {
        self.peek_reply_target_cwd = cwd;
    }

    /// Applied only when it differs from the daemon's current root, and only when the user composes
    /// into the reply (never on a bare cursor move), because `retarget` throws away the built matcher
    /// daemon and the next @-use rebuilds it.
    fn ensure_peek_reply_cwd(&mut self) {
        if let Some(target) = self.peek_reply_target_cwd.clone()
            && self.peek_reply_cwd.as_deref() != Some(target.as_path())
        {
            self.peek_reply.file_search.retarget(&target);
            self.peek_reply_cwd = Some(target);
        }
    }

    /// The file-search state backing the `@` dropdown that is actually on screen: the peek reply's while the panel is on screen (the dropdown is drawn
    /// from `peek_reply` then; see `render_dashboard`), otherwise the dispatch box's.
    /// Used to route mouse-wheel scrolling to the SAME picker the user is looking at, so wheel navigation matches the rendered list.
    pub(crate) fn dropdown_file_search_mut(
        &mut self,
    ) -> &mut crate::views::file_search::FileSearchState {
        if self.peek_owns_input() {
            &mut self.peek_reply.file_search
        } else {
            &mut self.dispatch.file_search
        }
    }

    /// Feed a key to the reply widget after ensuring its `@` picker is rooted at the peeked agent's cwd.
    /// All reply-composing paths route through here so the lazy retarget lands before a
    /// freshly typed `@` kicks off the directory walk on a stale root.
    fn peek_reply_handle_key(&mut self, key: &KeyEvent) -> PromptEvent {
        self.ensure_peek_reply_cwd();
        self.peek_reply.handle_key(key)
    }

    pub fn close_peek(&mut self) {
        self.set_peek(None);
    }

    /// Atomically clear all popup state when the overlay closes. Centralising the clear here keeps the
    /// invariant honest at every close site (Esc / Ctrl+\\ key handlers, `[✗]` mouse click,
    /// `dispatch_exit_dashboard`, `dispatch_open_dashboard`'s toggle branch).
    pub fn close_popup(&mut self) {
        self.attached_agent = None;
        self.popup_close_rect = None;
        self.popup_outer_rect = None;
    }

    /// Top-level input handler.
    /// Mirrors `AgentView::handle_input`; returns an [`InputOutcome`] for the app to dispatch.
    pub fn handle_input(&mut self, ev: &Event, registry: &ActionRegistry) -> InputOutcome {
        self.handle_input_with_paste_provenance(
            ev,
            registry,
            crate::app::app_view::PasteProvenance::Terminal,
        )
    }

    pub(crate) fn handle_input_with_paste_provenance(
        &mut self,
        _ev: &Event,
        _registry: &ActionRegistry,
        _paste_provenance: crate::app::app_view::PasteProvenance,
    ) -> InputOutcome {
        InputOutcome::Unchanged
    }

    pub(crate) fn complete_clipboard_attachment_paste(
        &mut self,
        _ctx: crate::app::actions::ClipboardPasteContext,
        _image: crate::app::actions::ProbedAttachment,
        _file_urls: Option<String>,
    ) -> crate::app::actions::ClipboardPasteCompletion {
        crate::app::actions::ClipboardPasteCompletion::Dropped
    }

    pub(crate) fn take_deferred_sends_after_paste(&mut self) -> Vec<crate::app::actions::Action> {
        Vec::new()
    }

    pub(crate) fn peek_owns_input(&self) -> bool {
        false
    }

    pub fn reanchor_selection(&mut self, _rows: &[DashboardRow]) {}
}

pub fn parse_filter(_text: &str) -> FilterValue {
    FilterValue::None
}

pub fn parse_row_state_token(_s: &str) -> Option<RowState> {
    None
}

pub fn load_persisted_enabled() -> Option<bool> {
    Some(false)
}

pub fn load_persisted() -> Option<PersistedDashboard> {
    None
}

pub fn load_persisted_from_path(_path: &std::path::Path) -> Option<PersistedDashboard> {
    None
}

pub fn write_persisted(_p: &PersistedDashboard) -> std::io::Result<()> {
    Ok(())
}

pub fn write_persisted_to_path(
    _path: &std::path::Path,
    _p: &PersistedDashboard,
) -> std::io::Result<()> {
    Ok(())
}

pub fn compact_cwd(cwd: &Path, _home: Option<&str>) -> String {
    cwd.display().to_string()
}
