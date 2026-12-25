//! In-process switch between `/minimal` and `/fullscreen`.
//! It covers the terminal transition plus re-seeding of every mode-derived piece of state that startup decides once.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::event;
use crossterm::execute;
use crossterm::terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};

use super::{PagerTerminal, ScreenMode};
use crate::app::agent_view::AgentView;
use crate::app::app_view::AppView;

// Resolve the regular theme at most once: re-resolving on a later round-trip would clobber an in-session /theme choice held in the cache
static THEME_RESOLVED_FOR_FULL_TUI: AtomicBool = AtomicBool::new(false);

pub(super) fn mark_theme_resolved() {
    THEME_RESOLVED_FOR_FULL_TUI.store(true, Ordering::Release);
}

/// Re-seed every mode-derived piece of app state (pure state, no terminal escapes); keep in lockstep with the startup seeding sites.
pub(crate) fn reseed_screen_mode(app: &mut AppView, mode: ScreenMode) {
    super::apply_screen_mode_globals(mode);

    if !mode.is_minimal() && !THEME_RESOLVED_FOR_FULL_TUI.swap(true, Ordering::AcqRel) {
        let late_theme = crate::theme::cache::resolve_initial_theme_no_osc11();
        crate::theme::cache::set(late_theme);
        tracing::info!(?late_theme, "mode switch: resolved regular theme");
    }

    app.screen_mode = mode;
    app.registry = crate::actions::ActionRegistry::defaults_for(mode);
    app.welcome_prompt.set_screen_mode(mode);
    // Minimal turns mouse capture off; without a motion event the last hover would stick.
    app.last_mouse_pos = None;
    for agent in app.agents.values_mut() {
        reseed_agent_screen_mode(agent, mode);
    }
}

fn reseed_agent_screen_mode(agent: &mut AgentView, mode: ScreenMode) {
    agent.prompt.set_screen_mode(mode);
    agent.clear_pointer_hover();
    if !mode.is_minimal() {
        agent.scrollback.reapply_thinking_fold_policy();
    }
    for child in agent.subagent_views.values_mut() {
        reseed_agent_screen_mode(child, mode);
    }
}

/// Result of [`transition_terminal`].
#[derive(Debug)]
pub(crate) enum ModeSwitchOutcome {
    /// The terminal is live in the target mode; the caller must reseed and fully repaint.
    Switched,
    /// Rolled back; the terminal stays in the previous mode and app state is untouched.
    Aborted(String),
    /// Terminal state is unknown; the caller must fall back to the exec relaunch.
    NeedsExecFallback(String),
}

/// Switch the live terminal between screen modes in place (escapes and viewport only; app state is the caller's `reseed_screen_mode`).
pub(crate) fn transition_terminal(
    terminal: &mut PagerTerminal,
    from: ScreenMode,
    to: ScreenMode,
    minimal_live_rows: u16,
    input_paused: &AtomicBool,
    reader_parked: &AtomicBool,
    input_rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::event_loop::TimedInputEvent>,
) -> ModeSwitchOutcome {
    if !super::event_loop::park_input_reader(
        input_paused,
        reader_parked,
        Duration::from_millis(500),
    ) {
        input_paused.store(false, Ordering::Release);
        return ModeSwitchOutcome::Aborted(
            "terminal input reader did not park before the mode switch".to_owned(),
        );
    }
    let writer_sync = terminal.backend_mut().writer_mut().writer_sync().clone();
    let drained = match writer_sync.wait_drained(Duration::from_millis(750)) {
        Ok(crate::render::draw::WriterDrain::Drained) => Ok(()),
        Ok(crate::render::draw::WriterDrain::TimedOut) => {
            Err("terminal writer did not drain before the mode switch".to_owned())
        }
        Err(error) => Err(format!("terminal writer failed: {error}")),
    };
    if let Err(reason) = drained {
        input_paused.store(false, Ordering::Release);
        return ModeSwitchOutcome::Aborted(reason);
    }

    let outcome = perform_screen_transition(terminal, from, to, minimal_live_rows);

    // Only input that raced in before the reader parked can reach this channel; later input stays in the tty
    while input_rx.try_recv().is_ok() {}
    input_paused.store(false, Ordering::Release);
    outcome
}

fn perform_screen_transition(
    _terminal: &mut PagerTerminal,
    _from: ScreenMode,
    to: ScreenMode,
    _minimal_live_rows: u16,
) -> ModeSwitchOutcome {
    match to {
        ScreenMode::Minimal => ModeSwitchOutcome::Switched,
        ScreenMode::Fullscreen | ScreenMode::Inline => ModeSwitchOutcome::Aborted(
            "Only Minimal mode is supported in this lightweight build".to_owned(),
        ),
    }
}

/// Append `block` without landing after a live agent stream.
/// A non-thinking entry behind a streaming message makes minimal treat the stream as closed (`commit.rs::agent_message_stream_closed`).
/// The partial reply then commits early and freezes.
pub(crate) fn push_block_behind_live_stream(
    sb: &mut crate::scrollback::state::ScrollbackState,
    block: crate::scrollback::block::RenderBlock,
) {
    let anchor = (0..sb.len()).find_map(|i| {
        sb.entry(i)
            .and_then(|e| (e.is_running && !sb.is_committed(e.id)).then_some(e.id))
    });
    match anchor {
        Some(id) => {
            sb.insert_block_before(id, block);
        }
        None => {
            sb.push_block(block);
        }
    }
}

/// Close user-opened overlays minimal never paints (they would keep owning input while invisible); agent-initiated prompts are left alone.
pub(crate) fn dismiss_fullscreen_only_surfaces(app: &mut AppView) {
    let writer = app.escape_writer.clone();
    for agent in app.agents.values_mut() {
        dismiss_agent_surfaces(agent, &writer);
    }
}

fn dismiss_agent_surfaces(agent: &mut AgentView, writer: &crate::render::draw::EscapeWriter) {
    if agent.gboom.take().is_some() {
        // Pop the game's kitty layer or later keys carry unexpected release events.
        super::pop_gboom_keyboard_flags(writer);
    }
    agent.image_viewer = None;
    agent.video_viewer = None;
    agent.line_viewer = None;
    agent.dismiss_block_viewer();
    agent.persona_detail = None;
    agent.agents_modal = None;
    agent.show_goal_detail = false;
    for child in agent.subagent_views.values_mut() {
        dismiss_agent_surfaces(child, writer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reseed_round_trip_flips_every_mode_derived_gate() {
        // Serializes process-global mutation with other theme-touching tests.
        let _guard = crate::theme::cache::pin_theme();
        // Pretend startup resolved a theme so reseed never reads the host config.
        mark_theme_resolved();

        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let agent_id = *app.agents.keys().next().expect("agent present");
        let child =
            crate::app::agent_view::test_agent_view(Some("sess-1"), std::path::PathBuf::from("."));
        app.agents
            .get_mut(&agent_id)
            .expect("agent present")
            .insert_test_child("sub-1".to_string(), Box::new(child));

        for &(mode, minimal) in &[
            (ScreenMode::Minimal, true),
            (ScreenMode::Fullscreen, false),
            (ScreenMode::Minimal, true),
        ] {
            reseed_screen_mode(&mut app, mode);

            assert_eq!(app.screen_mode, mode);
            assert_eq!(crate::app::minimal_mode_active(), minimal);
            assert_eq!(crate::app::current_screen_mode(), mode);
            assert_eq!(crate::views::modal_window::embedded(), minimal);
            assert_eq!(crate::render::scrollbar::scrollbars_hidden(), minimal);
            assert_eq!(crate::theme::cache::terminal_native_locked(), minimal);
            assert_eq!(
                crate::terminal::image::scrollback_inline_overlay_forced_off(),
                minimal
            );
            assert_eq!(
                app.welcome_prompt.slash_controller.screen_mode(),
                mode,
                "welcome prompt slash gate"
            );
            let Some(agent) = app.agents.get(&agent_id) else {
                panic!("missing agent {agent_id:?}");
            };
            assert_eq!(agent.is_minimal_mode(), minimal, "agent gate");
            let child = agent
                .subagent_views
                .values()
                .next()
                .expect("subagent present");
            assert_eq!(child.is_minimal_mode(), minimal, "subagent gate");
        }

        // Leave the fullscreen baseline other tests expect.
        reseed_screen_mode(&mut app, ScreenMode::Fullscreen);
    }

    /// GB-5502: after fullscreen → minimal → fullscreen, thinking folds must fold
    /// back shut and the pre-switch pointer highlight must not stick.
    #[test]
    fn reseed_to_fullscreen_refolds_thinking_and_clears_hover() {
        use crate::scrollback::block::RenderBlock;
        use crate::scrollback::types::DisplayMode;

        // Serializes process-global mutation with other theme-touching tests.
        let _guard = crate::theme::cache::pin_theme();
        mark_theme_resolved();

        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let agent_id = *app.agents.keys().next().expect("agent present");
        let agent = app.agents.get_mut(&agent_id).expect("agent present");

        let thought = agent
            .scrollback
            .push_block(RenderBlock::thinking("reasoning body"));
        agent
            .scrollback
            .get_by_id_mut(thought)
            .expect("thinking entry")
            .set_display_mode(DisplayMode::Expanded);
        agent.hovered_entry = Some(0);
        agent.hovered_prompt = true;
        agent.hit_context.hovered = true;

        reseed_screen_mode(&mut app, ScreenMode::Minimal);
        reseed_screen_mode(&mut app, ScreenMode::Fullscreen);

        let Some(agent) = app.agents.get(&agent_id) else {
            panic!("missing agent {agent_id:?}");
        };
        assert_eq!(
            agent
                .scrollback
                .get_by_id(thought)
                .expect("thinking entry")
                .display_mode(),
            DisplayMode::Collapsed,
            "minimal's Expanded stamp must not survive the return to fullscreen"
        );
        assert_eq!(agent.hovered_entry, None, "entry hover cleared");
        assert!(!agent.hovered_prompt, "prompt hover cleared");
        assert!(!agent.hit_context.hovered, "hit-area hover cleared");
    }

    #[test]
    fn push_behind_live_stream_anchors_before_first_uncommitted_running_entry() {
        use crate::scrollback::block::RenderBlock;
        use crate::scrollback::entry::ScrollbackEntry;
        use crate::scrollback::state::ScrollbackState;

        let mut sb = ScrollbackState::new();
        sb.push_block(RenderBlock::system("done"));
        // Committed running entry (the BgTask shape): must be skipped as anchor.
        sb.push(ScrollbackEntry::running(RenderBlock::system("bg task")));
        sb.mark_committed(0);
        sb.mark_committed(1);
        let stream = sb.push(ScrollbackEntry::running(RenderBlock::system("streaming")));

        push_block_behind_live_stream(&mut sb, RenderBlock::system("marker"));
        assert_eq!(
            sb.index_of_id(stream),
            Some(3),
            "marker must land before the live stream, not after it"
        );

        // No uncommitted running entry left: plain append.
        let mut idle = ScrollbackState::new();
        let a = idle.push_block(RenderBlock::system("a"));
        push_block_behind_live_stream(&mut idle, RenderBlock::system("marker"));
        assert_eq!(idle.index_of_id(a), Some(0));
        assert_eq!(idle.len(), 2);
    }
}
