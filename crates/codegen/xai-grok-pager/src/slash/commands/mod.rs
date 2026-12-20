//! Each command lives in its own submodule. This module re-exports command structs and provides `builtin_commands()` for registry construction.
pub mod btw;
pub mod cd;
pub mod compact;
pub mod config_agents;
pub mod context;
pub mod context_window;
pub mod copy;
pub mod debug;
pub mod doctor;
pub mod edit_prompt;
pub mod effort;
pub mod effort_levels;
pub mod exit;
pub mod expand;
pub mod export;
pub mod fork;
pub mod help;
pub mod history;
pub mod model;
pub mod multiline;
pub mod plugin;
pub mod queue;
pub mod recap;
pub mod rename;
pub mod rewind;
pub mod session_info;
pub mod settings_cmd;
pub mod tasks;
pub mod transcript;

use super::command::SlashCommand;
use std::sync::Arc;

/// All pager-local builtin commands, in menu order: this vec breaks ties after MRU recency and tags, so moving an entry moves it in the menu.
///
/// This is the single source of truth for the builtin command set. The registry is constructed from this list.
pub fn builtin_commands() -> Vec<Arc<dyn SlashCommand>> {
    use xai_grok_shell::freehand::SessionMode;
    let mode = xai_grok_shell::freehand::effective_session_mode_fast(None);
    let mut cmds: Vec<Arc<dyn SlashCommand>> = vec![
        // Core session & workspace commands.
        Arc::new(settings_cmd::SettingsCommand),

        // Per turn.
        Arc::new(effort::EffortCommand),
        Arc::new(context_window::ContextWindowCommand),
        Arc::new(model::ModelCommand),
        Arc::new(context::ContextCommand),
        Arc::new(compact::CompactCommand),
        Arc::new(fork::ForkCommand),
        // Steering the work in front of you.
        Arc::new(rewind::RewindCommand),
        Arc::new(expand::ExpandCommand),
        Arc::new(edit_prompt::EditPromptCommand),
        Arc::new(queue::QueueCommand),
        // This session and what came out of it.
        Arc::new(session_info::SessionInfoCommand),
        Arc::new(rename::RenameCommand),
        Arc::new(history::HistoryCommand),
        Arc::new(transcript::TranscriptCommand),
        Arc::new(export::ExportCommand),
        Arc::new(copy::CopyCommand),
        Arc::new(tasks::TasksCommand),
        // Settings and display.
        Arc::new(multiline::MultilineCommand),
        // Navigation & maintenance.
        Arc::new(cd::CdCommand),
        Arc::new(doctor::DoctorCommand),
        Arc::new(help::HelpCommand),
        Arc::new(exit::ExitCommand),
        // Debug toggles: always registered, listed only on debug binaries.
        Arc::new(debug::DebugCommand),
    ];
    if mode != SessionMode::Freehand {
        cmds.push(Arc::new(recap::RecapCommand));
    }
    if mode == SessionMode::Grok {
        cmds.push(Arc::new(btw::BtwCommand));
        cmds.push(Arc::new(plugin::SkillsCommand));
        cmds.push(Arc::new(plugin::HooksCommand));
        cmds.push(Arc::new(config_agents::ConfigAgentsCommand));
    }
    cmds
}
