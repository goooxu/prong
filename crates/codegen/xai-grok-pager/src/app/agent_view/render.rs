//! Frame rendering for [`AgentView`]: the `draw` entry point plus shortcut hints.
use super::{
    ActivePane, AgentPane, AgentView, AgentViewLayout, BlockingCard, ComposerRoute, CtaPhase,
    EscStep, InlineMediaHitAreas, KeyOwner, MODE_BANNER_FADE_TICKS, PromptMode, ViewSurface,
    collect_citation_links, dropdown_content_inset, dropdown_items_width, record_dot_pulse,
    render_dropdown_chrome, supports_osc22,
};
use crate::actions::{ActionId, ActionRegistry};
use crate::key;
use crate::render::SafeBuf;
use crate::render::line_utils::truncate_line;
use crate::scrollback::block::BlockContent;
use crate::scrollback::layout::HorizontalLayout;
use crate::scrollback::render::ScratchBuffer;
use crate::scrollback::text_selection::{
    ResolvedSelectionBoundaries, ResolvedSelectionModel, render_active_selection_overlay,
    render_block_drag_overlay, render_persistent_selection_overlay,
};
use crate::theme::Theme;
use crate::views::agent::AgentViewLayoutParams;
use crate::views::btw_overlay::BTW_OVERLAY_ENTRY_IDX;
use crate::views::modal;
use crate::views::plan_approval_view::PlanApprovalFocus;
use crate::views::prompt_widget::{PromptBg, PromptFlag, PromptInfo, PromptStyle, mode_flags};
use crate::views::question_view::QUESTION_VIEW_HPAD;
use crate::views::shortcuts_bar::{HintItem, PendingHint, ShortcutsBar};
use crate::views::{agent, turn_status};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::collections::HashSet;
use std::time::Instant;
/// AppView-owned per-frame inputs to [`AgentView::draw`]: state the agent view cannot see itself (voice pipeline, Esc ownership, status row).
/// Grouped (mirroring `WelcomeRenderParams`) so the next app-level render fact extends this struct instead of every `draw` call site.
/// Tests take `Default` and override only what they exercise.
#[derive(Default)]
pub struct AppRenderParams<'a> {
    /// Voice feature available (shows the mic affordances).
    pub voice_available: bool,
    /// Mic open and streaming on the active surface; drives the recording row and the prompt voice overlay.
    pub voice_listening: bool,
    /// Interim transcript for the prompt overlay while dictating.
    pub voice_interim: Option<&'a str>,
    /// The status row this frame paints, or `Off` when this frame has none.
    pub status_line: crate::views::status_line::StatusLineFrame,
    pub workspace_dashboard_enabled: bool,
    /// Header chrome the dashboard adds when this view is its session overlay: the agent's title (omitted when the session is
    /// unnamed) and its `i/n` position in the overlay's cycle order. `position` is `None` outside the overlay or for an agent the
    /// dashboard filter hid; a lone agent gets `Some((1, 1))`, so the switcher gates on [`OverlayHeader::can_cycle`], not `is_some`.
    pub overlay_header: OverlayHeader<'a>,
    /// The footer's `Ctrl+X` label when this view stands in for another agent (a subagent's fullscreen takeover): the
    /// parent's resolved stop/archive/close action, which the child cannot compute from its own state.
    pub overlay_stop_label: Option<&'static str>,
}
/// What the dashboard overlay contributes to the header row (see [`AppRenderParams::overlay_header`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct OverlayHeader<'a> {
    pub title: Option<&'a str>,
    pub position: Option<(usize, usize)>,
}
impl OverlayHeader<'_> {
    /// The `i/n` position when `‹`/`›` have anything to cycle through.
    pub fn cycle_position(&self) -> Option<(usize, usize)> {
        self.position.filter(|(_, n)| *n > 1)
    }
    /// Whether the header shows the switcher and the footer its prev/next hint.
    pub fn can_cycle(&self) -> bool {
        self.cycle_position().is_some()
    }
}
/// What the bottom shortcuts bar renders this frame.
enum ShortcutsBarContent {
    /// A blocking surface's own keys, rendered as given.
    Surface(Vec<HintItem>),
    /// The focused pane's keys, trimmed to the compact bar with the cheatsheet hint appended.
    Pane(Vec<HintItem>),
    /// Nothing: the row belongs to a surface that paints it itself.
    Hidden,
}
impl AgentView {
    pub(crate) fn live_standalone_subagent_tokens(&self) -> u64 {
        self.subagent_sessions
            .values()
            .filter(|info| info.is_running() && info.attempt.workflow_run_id.is_none())
            .map(|info| {
                info.completed_attempt_tokens
                    .saturating_add(info.attempt.tokens_used.unwrap_or(0))
            })
            .fold(0, u64::saturating_add)
    }
    pub(crate) fn update_scrollback_selection_state(
        &mut self,
        model: ResolvedSelectionModel,
        boundaries: ResolvedSelectionBoundaries,
    ) {
        self.last_scrollback_selection_model = model;
        self.last_scrollback_selection_boundaries = boundaries;
    }
    fn clear_scrollback_selection_state(&mut self) {
        self.update_scrollback_selection_state(Default::default(), Default::default());
    }
    /// Keep [`Self::timeline_hover_preview`] in sync with [`Self::timeline_hover`].
    /// Called when hover changes (mouse Moved or rail rebuild under a stationary pointer) so render can borrow the cached text.
    pub(crate) fn sync_timeline_hover_preview(&mut self) {
        match self.timeline_hover {
            Some(crate::views::timeline::TimelineHit::Tick(turn_idx)) => {
                if self
                    .timeline_hover_preview
                    .as_ref()
                    .is_some_and(|(idx, _)| *idx == turn_idx)
                {
                    return;
                }
                self.timeline_hover_preview = self
                    .scrollback
                    .turn_preview(turn_idx)
                    .map(|text| (turn_idx, text));
            }
            _ => self.timeline_hover_preview = None,
        }
    }
    /// Shortcut hints for the plan-approval prompt/comment focus states.
    /// Shared by `draw` and the cheatsheet Current section.
    /// `Tab:plan` is omitted when there is nothing to open (empty approval and no line viewer) so the footer never advertises a dead key.
    fn plan_approval_shortcut_hints(
        &self,
        pav: &crate::views::plan_approval_view::PlanApprovalViewState,
    ) -> Vec<HintItem> {
        match pav.focus {
            PlanApprovalFocus::Commenting => {
                vec![
                    HintItem::new(key!(Enter), "save comment"),
                    HintItem::new(key!(Esc), "cancel"),
                ]
            }
            PlanApprovalFocus::Prompt => {
                let has_content = !pav.comments.is_empty() || !self.prompt.text().trim().is_empty();
                if has_content {
                    vec![
                        HintItem::new(key!(Enter), "request changes"),
                        HintItem::new(key!(Tab), "plan"),
                        HintItem::new(key!(Esc), "back"),
                    ]
                } else {
                    vec![
                        HintItem::new(key!('a'), "approve"),
                        HintItem::new(key!(Tab), "plan"),
                        HintItem::new(key!(Esc), "back"),
                    ]
                }
            }
            PlanApprovalFocus::Preview => {
                vec![
                    HintItem::new(key!('y'), "copy plan"),
                    HintItem::new(key!(Tab), "prompt"),
                ]
            }
        }
    }
    /// The one-line freeform answer row, growing with what the user types.
    fn freeform_editor_h(&self, inner_width: u16, cap: u16, style: &PromptStyle) -> u16 {
        let question_text_w = crate::views::question_view::inline_text_width(inner_width);
        self.prompt
            .desired_height(question_text_w, style, false, cap)
    }
    /// The `Esc` hint for the focused card, named by the rung the key actually takes ([`EscStep`]).
    fn card_esc_hint(&self) -> HintItem {
        HintItem::new(key!(Esc), self.card_esc().map_or("back", EscStep::label))
    }
    /// Shortcut hints for an open `ask_user_question` card.
    fn question_shortcut_hints(
        &self,
        qv: &crate::views::question_view::QuestionViewState,
    ) -> Vec<HintItem> {
        use crate::views::question_view::QuestionFocus;
        let esc = self.card_esc_hint();
        match qv.focus {
            QuestionFocus::InputMode if self.prompt.file_search_visible() => {
                vec![
                    HintItem::paired(key!(Up), key!(Down), "nav"),
                    HintItem::new(key!(Tab), "accept"),
                    HintItem::new(key!(Right), "drill"),
                    esc,
                ]
            }
            QuestionFocus::InputMode => vec![HintItem::new(key!(Enter), "submit"), esc],
            QuestionFocus::Navigation if qv.is_prompt_blocked() => {
                vec![HintItem::new(key!(Tab), "next answer"), esc]
            }
            QuestionFocus::Navigation => {
                vec![
                    HintItem::new(key!(Tab), "next answer"),
                    esc,
                    HintItem::new(key!('X'), "dismiss"),
                ]
            }
        }
    }
    fn permission_shortcut_hints(
        &self,
        perm: &crate::views::permission_view::PermissionViewState,
    ) -> Vec<HintItem> {
        use crate::views::permission_view::PermissionFocus;
        let perm_content_w = self
            .pane_areas
            .prompt
            .width
            .saturating_sub(QUESTION_VIEW_HPAD) as usize;
        let ctrl_f_hint = perm.has_collapsible_display(perm_content_w).then(|| {
            let label = if perm.args_expanded {
                "collapse"
            } else {
                "expand"
            };
            HintItem::new(key!('f', CONTROL), label)
        });
        match perm.focus {
            PermissionFocus::FollowupInput => {
                let mut hints = vec![HintItem::new(key!(Enter), "send")];
                hints.extend(ctrl_f_hint);
                hints.push(self.card_esc_hint());
                hints
            }
            PermissionFocus::PatternEdit => {
                let mut hints = vec![HintItem::new(key!(Enter), "save")];
                hints.extend(ctrl_f_hint);
                hints.push(self.card_esc_hint());
                hints
            }
            PermissionFocus::Options => {
                use crate::input::key::KeyShortcut;
                use crossterm::event::{KeyCode, KeyModifiers};
                let n = perm.options.len().min(9) as u8;
                let last_ch = char::from(b'0' + n.max(1));
                let last_key = KeyShortcut::new(KeyCode::Char(last_ch), KeyModifiers::NONE);
                let mut hints = vec![HintItem::paired(key!('1'), last_key, "select")];
                if perm.options.len() > 1 {
                    hints.push(HintItem::new(key!(Tab), "next option"));
                }
                if perm.has_adjustable_scope() {
                    hints.push(HintItem::paired(key!(Left), key!(Right), "scope"));
                }
                if perm.has_editable_bash_pattern() {
                    hints.push(HintItem::new(key!('e'), "edit pattern"));
                }
                hints.extend(ctrl_f_hint);
                hints.push(HintItem::new(key!('c', CONTROL), "cancel"));
                hints.push(self.card_esc_hint());
                hints
            }
        }
    }
    /// Returns the *exact* hints the bottom shortcuts bar would render right now.
    /// Single source of truth for context-sensitive shortcuts (pane, overlays, sub-modes, selection state, turn running, plan/queue).
    /// Both the bar renderer and the Ctrl+. cheatsheet Current section delegate here, so the two stay identical in the active context.
    pub fn current_shortcut_hints(&self, registry: &ActionRegistry) -> Vec<HintItem> {
        match self.shortcuts_bar_content(registry) {
            ShortcutsBarContent::Surface(hints) | ShortcutsBarContent::Pane(hints) => hints,
            ShortcutsBarContent::Hidden => vec![],
        }
    }
    fn plan_approval_bar(
        &self,
        pav: &crate::views::plan_approval_view::PlanApprovalViewState,
    ) -> ShortcutsBarContent {
        let hints = self.plan_approval_shortcut_hints(pav);
        if hints.is_empty() {
            ShortcutsBarContent::Hidden
        } else {
            ShortcutsBarContent::Surface(hints)
        }
    }
    /// The bar names the surface the keys actually reach, so it asks [`AgentView::key_owner`] rather than keeping an order of its own.
    fn shortcuts_bar_content(&self, registry: &ActionRegistry) -> ShortcutsBarContent {
        use crate::views::shortcuts_bar::HintItem;
        match self.key_owner() {
            KeyOwner::LineViewer => self.line_viewer_bar(),
            KeyOwner::BlockViewer => ShortcutsBarContent::Surface(
                self.block_viewer
                    .as_ref()
                    .map(|viewer| viewer.shortcuts_hints())
                    .unwrap_or_default(),
            ),
            KeyOwner::Card(BlockingCard::Permission) => ShortcutsBarContent::Surface(
                self.focused_permission()
                    .map(|perm| self.permission_shortcut_hints(perm))
                    .unwrap_or_default(),
            ),
            KeyOwner::PlanApproval => self
                .plan_approval_view
                .as_ref()
                .map_or(ShortcutsBarContent::Hidden, |pav| {
                    self.plan_approval_bar(pav)
                }),
            KeyOwner::Card(BlockingCard::CancelTurn) => ShortcutsBarContent::Surface(vec![
                HintItem::paired(key!('1'), key!('4'), "select"),
                HintItem::new(key!(Tab), "next choice"),
                HintItem::new(key!(Enter), "confirm"),
                self.card_esc_hint(),
            ]),
            KeyOwner::Card(BlockingCard::Question) => ShortcutsBarContent::Surface(
                self.focused_question()
                    .map(|qv| self.question_shortcut_hints(qv))
                    .unwrap_or_default(),
            ),
            KeyOwner::Card(BlockingCard::McpElicitation) => ShortcutsBarContent::Surface(vec![
                HintItem::new(key!(Enter), "accept / toggle"),
                HintItem::new(key!('d'), "decline"),
                HintItem::new(key!('c', CONTROL), "cancel"),
                HintItem::new(key!(Tab), "next field"),
                self.card_esc_hint(),
            ]),
            KeyOwner::Pane => ShortcutsBarContent::Pane(self.normal_pane_hints(registry)),
        }
    }
    /// An open line viewer paints its own hints over this row further down `draw`, so the bar is silent.
    /// The two exceptions, where the viewer defers: the plan-approval prompt, whose keys the viewer's intercept forwards, and a casual comment draft.
    fn line_viewer_bar(&self) -> ShortcutsBarContent {
        use crate::views::shortcuts_bar::HintItem;
        if let Some(pav) = self
            .plan_approval_view
            .as_ref()
            .filter(|pav| pav.focus != PlanApprovalFocus::Preview)
        {
            return self.plan_approval_bar(pav);
        }
        if self.is_casual_commenting() {
            return ShortcutsBarContent::Surface(vec![
                HintItem::new(key!(Enter), "save comment"),
                HintItem::new(key!(Esc), "cancel"),
            ]);
        }
        ShortcutsBarContent::Hidden
    }
    /// Shared "normal pane" hints: the flag computation, `build_hints`, and the queue hint.
    /// Single source of truth for the two former duplicated blocks in `current_shortcut_hints` and `draw`.
    fn normal_pane_hints(&self, registry: &ActionRegistry) -> Vec<HintItem> {
        let fold_label = self.selected_fold_label();
        let is_editing = matches!(self.prompt_mode, PromptMode::EditingQueued { .. });
        let selected_entry = self
            .scrollback
            .selected()
            .and_then(|idx| self.scrollback.entry(idx));
        let selected_is_group_header = self
            .scrollback
            .selected()
            .is_some_and(|idx| self.scrollback.entry_content_hidden_by_group(idx));
        let (selected_supports_copy, selected_meta_label, selected_supports_fullscreen) =
            if self.active_pane == ActivePane::Tasks {
                let has_selected = self.tasks.selected_task_id().is_some_and(|tid| {
                    self.session
                        .bg_tasks
                        .get(tid)
                        .is_some_and(|t| !t.stdout.is_empty())
                });
                let has_any_selected = self.tasks.selected_task_id().is_some();
                (has_selected, None, has_any_selected)
            } else if self.active_pane == ActivePane::Scrollback {
                let is_bg_task = selected_entry.is_some_and(|e| {
                    matches!(e.block, crate::scrollback::block::RenderBlock::BgTask(_))
                });
                if is_bg_task {
                    let has_stdout = selected_entry
                        .and_then(|e| {
                            if let crate::scrollback::block::RenderBlock::BgTask(b) = &e.block {
                                Some(&b.task_id)
                            } else {
                                None
                            }
                        })
                        .is_some_and(|tid| {
                            self.session
                                .bg_tasks
                                .get(tid)
                                .is_some_and(|t| !t.stdout.is_empty())
                        });
                    (has_stdout, None, true)
                } else {
                    let is_viewable_subagent = selected_entry.is_some_and(|e| {
                        if let crate::scrollback::block::RenderBlock::Subagent(ref sb) = e.block {
                            self.subagent_views.contains_key(&sb.child_session_id)
                        } else {
                            false
                        }
                    });
                    (
                        !selected_is_group_header
                            && selected_entry.is_some_and(|e| e.block.supports_copy()),
                        selected_entry
                            .and_then(|e| e.block.copy_meta_label())
                            .filter(|_| !selected_is_group_header),
                        selected_entry.is_some_and(|e| e.block.supports_fullscreen())
                            || is_viewable_subagent,
                    )
                }
            } else {
                (
                    !selected_is_group_header
                        && selected_entry.is_some_and(|e| e.block.supports_copy()),
                    selected_entry
                        .and_then(|e| e.block.copy_meta_label())
                        .filter(|_| !selected_is_group_header),
                    selected_entry.is_some_and(|e| e.block.supports_fullscreen()),
                )
            };
        let can_demote = self.surface() == ViewSurface::Root
            && self
                .session
                .tracker
                .running_execute_tool_call_id()
                .is_some();
        let selected_can_kill = if self.surface() == ViewSurface::ChildTakeover {
            false
        } else if self.active_pane == ActivePane::Dock {
            self.dock_items()
                .get(self.dock_cursor)
                .copied()
                .is_some_and(|item| self.dock_stop_action(item).is_some())
        } else if self.active_pane == ActivePane::Tasks {
            self.tasks
                .selected_task_id()
                .and_then(|tid| self.session.bg_tasks.get(tid))
                .is_some_and(|t| {
                    t.status == crate::app::agent::BgTaskStatus::Running && !t.pending_kill
                })
        } else if self.active_pane == ActivePane::Scrollback {
            !selected_is_group_header
                && selected_entry
                    .and_then(|e| {
                        if let crate::scrollback::block::RenderBlock::BgTask(b) = &e.block {
                            Some(&b.task_id)
                        } else {
                            None
                        }
                    })
                    .and_then(|tid| self.session.bg_tasks.get(tid))
                    .is_some_and(|t| {
                        t.status == crate::app::agent::BgTaskStatus::Running && !t.pending_kill
                    })
        } else {
            false
        };
        let thinking_label = self.scrollback.thinking_fold_label();
        let selected_is_user_prompt = selected_entry.is_some_and(|e| e.block.is_user_prompt());
        let selected_is_agent_message = selected_entry.is_some_and(|e| e.block.is_agent_message());
        let mut hints = agent::build_hints(
            self.active_pane,
            self.parked_card()
                .map_or_else(agent::prompt_focus_hint, BlockingCard::focus_hint),
            &self.prompt,
            registry,
            is_editing,
            fold_label,
            if self.active_pane == ActivePane::Dock {
                self.dock_enter_label()
            } else {
                self.scrollback.selected_group_header_fold_label()
            },
            "prompt",
            thinking_label,
            if matches!(self.active_pane, ActivePane::Tasks | ActivePane::Dock) {
                self.tasks.show_done()
            } else {
                self.todo.show_done()
            },
            selected_supports_copy,
            selected_meta_label,
            selected_supports_fullscreen,
            can_demote,
            selected_can_kill,
            self.multiline_mode,
            self.vim_mode,
            self.surface(),
            (self.session.state.is_turn_running() || self.wake_turn_active())
                && !self.renders_parked(),
            !self.visible_queue_is_empty(),
            self.queue.mutation(),
            selected_is_user_prompt,
            selected_is_agent_message,
            crate::terminal::terminal_context().prefer_alt_enter_newline(),
            self.scrollback_search.as_ref(),
        );
        if (self.queue.is_visible() || !self.visible_queue_is_empty())
            && self.active_pane != ActivePane::Queue
            && !matches!(self.prompt_mode, PromptMode::EditingQueued { .. })
            && let Some(def) = registry.find(ActionId::ToggleQueue)
        {
            hints.push(def.hint());
        }
        if self.in_dashboard_overlay {
            hints.insert(
                0,
                HintItem::new(
                    registry
                        .find(ActionId::DashboardOverlayStop)
                        .map(|def| def.default_key)
                        .unwrap_or(key!('x', CONTROL)),
                    self.overlay_stop_label(),
                ),
            );
            if self.overlay_can_cycle {
                hints.insert(
                    0,
                    HintItem::paired(key!('[', CONTROL), key!(']', CONTROL), "prev/next agent"),
                );
            }
            hints.insert(0, HintItem::new(key!('\\', CONTROL), "dashboard"));
        }
        hints
    }
    /// The overlay footer's `Ctrl+X` label: the parent's resolved action when this view is a takeover, else this agent's own
    /// readiness under workspace dashboards, else the v1 `stop`.
    fn overlay_stop_label(&self) -> &'static str {
        self.overlay_stop_label.unwrap_or_else(|| {
            if self.workspace_dashboard_enabled {
                crate::app::dispatch::dashboard_stop_readiness(self)
                    .action()
                    .label()
            } else {
                "stop"
            }
        })
    }
    pub fn should_show_tip(&mut self) -> bool {
        false
    }
    /// Walking and copying the answer rows, counter first when the card holds more than one question.
    fn answer_footer_hints(
        qv: &crate::views::question_view::QuestionViewState,
        hint_style: Style,
        hint_key: Style,
    ) -> Vec<Span<'static>> {
        let mut left_spans: Vec<Span<'static>> = Vec::new();
        if qv.questions.len() > 1 {
            let counter = format!("[{}/{}] ", qv.active_tab + 1, qv.questions.len());
            left_spans.push(Span::styled(counter, hint_style));
        }
        left_spans.push(Span::styled("\u{2191}/\u{2193}", hint_key));
        left_spans.push(Span::styled(" navigate", hint_style));
        if qv.questions.len() > 1 {
            left_spans.push(Span::styled(" \u{b7} ", hint_style));
            left_spans.push(Span::styled("\u{2190}/\u{2192}", hint_key));
            left_spans.push(Span::styled(" question", hint_style));
        }
        if !qv.is_prompt_blocked() {
            left_spans.push(Span::styled(" \u{b7} ", hint_style));
            left_spans.push(Span::styled("y", hint_key));
            left_spans.push(Span::styled(" copy", hint_style));
        }
        left_spans
    }
    /// Fullscreen/Inline AgentView::draw removed (Minimal mode only).
    #[allow(clippy::too_many_arguments, unused_variables)]
    pub fn draw(
        &mut self,
        _area: Rect,
        _buf: &mut Buffer,
        _registry: &ActionRegistry,
        _scratch: &mut ScratchBuffer,
        _pending_hint: Option<PendingHint>,
        _overlay_focused: bool,
        _banner: super::BannerSlotParams<'_>,
        _in_dashboard_overlay: bool,
        _link_spans_out: &mut Vec<xai_ratatui_inline::LinkSpan>,
        _app_params: AppRenderParams<'_>,
    ) -> (Option<(u16, u16)>, Option<crate::terminal::overlay::PostFlush>) {
        (None, None)
    }
}
