//! Default settings catalog: every user-tunable preference registered in the settings modal.
//!
//! Defaults come from `UiConfig::default()` for SHELL/SHARED settings.
//! The `defaults_match_ui_config_default` test enforces this.

use super::registry::{
    DynamicEnumSource, EnumChoice, SettingCategory, SettingKind, SettingMeta, SettingOwner,
};
use crate::appearance::ScrollMode;
use crate::appearance::TextSelection;
use crate::appearance::permission_cursor::DefaultSelectedPermission;

use xai_grok_shell::agent::config::{Feature, UiConfig};
use xai_grok_shell::util::config::DISPLAY_REFRESH_DEFAULT_AUTO_CADENCE_ENABLED;
use xai_grok_tools::implementations::grok_build::ask_user_question;

// Int bounds for `max_thoughts_width`. `pub(crate)` so the dispatcher's clamp and the shell helper's defensive
// clamp share these bounds.
pub(crate) const MAX_THOUGHTS_WIDTH_MIN: i64 = 40;
pub(crate) const MAX_THOUGHTS_WIDTH_MAX: i64 = 500;

/// Registry key for `max_thoughts_width`; it is shared between the registry definition and the live-wrap-preview gate in the int stepper.
pub(crate) const MAX_THOUGHTS_WIDTH_KEY: &str = "max_thoughts_width";

// Theme choice catalogs. Canonical names MUST match `ThemeKind::display_name()`. The catalogs are shared by
// `theme`, `auto_dark_theme`, and `auto_light_theme`; the auto-* sub-pickers drop "auto" to avoid a circular
// reference.

/// Full theme catalog including the "auto" meta-variant; only `theme` uses it.

// Permission-mode catalog. Persisted values map onto runtime flags: "always-approve" ↔ yolo_mode = true
// (auto-approve all). `supports_preview: false` because toggling YOLO drains the permission queue (unsafe for
// per-keystroke preview).

// Choice order runs safe to unsafe: Default, Ask, Auto, Always approve
// "Always approve" at the end creates a speed bump against accidental selection

// Coding-data-sharing catalog. Two choices only: the pager has no `Option`/`Unset` representation for this field.
// `supports_preview: false` because toggling fires an async ACP call that can fail. Commit on Enter only.

// The setting's own description carries the full explanation, so the choices are bare labels; an empty description collapses each to a single line

// Plan-mode catalog. `Ask` mode is not exposed here; it is only reachable via Shift+Tab. `supports_preview: false`
// because toggling fires an ACP request that gates tool dispatch. Commit on Enter only.

// Default-selected-permission catalog. `always_allow_all_sessions` (the effective default) lands the cursor on the
// "Always allow on all sessions" (enable-always-approve) row. `supports_preview: false` because permission prompts
// aren't open in the modal background, so there is nothing to live-preview.

// Order matches the live permission prompt rendering (YOLO, always-allow, allow-once, reject) so the picker mirrors the real prompt
// Canonicals and display labels come from `DefaultSelectedPermission`, the single source of truth
// This table therefore can never drift from the parser, the dispatch toast, or the cursor logic


// Mid-turn follow-up routing. SHARED-owned, persisted to `[ui].follow_up_behavior`.
// Canonicals match `FollowUpBehavior::as_canonical`
const FOLLOW_UP_BEHAVIOR_CHOICES: &[EnumChoice] = &[
    EnumChoice {
        canonical: "queue",
        display: "Queue",
        description: "Hold follow-ups until the current turn finishes.",
    },
    EnumChoice {
        canonical: "steer",
        display: "Steer",
        description: "Inject follow-ups mid-turn at the next tool or model step.",
    },
];

// Mermaid-rendering catalog. SHELL-owned: persisted to `[ui].render_mermaid`. A pager-side process-wide cache
// mirror (`appearance::cache::*_render_mermaid`) serves the render hot path. Canonicals match
// `RenderMermaid::as_canonical`.


// Scroll-input catalog. SHELL-owned, persisted to `[ui].scroll_mode`.
// Canonical strings match `ScrollMode::as_canonical` (pinned by test).


// Hunk-tracker-mode catalog. SHELL-owned, persisted to `[ui].hunk_tracker_mode`.
// `disabled` is accepted as an alias for `off` at parse time but not shown as a choice


// Voice-capture-mode catalog. Alacritty 0.14 and earlier negotiates the protocol yet never reports releases, so
// hold stays hidden there.

// Voice STT language choices for the settings modal. Concrete codes must match `xai_grok_voice::STT_LANGUAGES`,
// the official Grok STT catalog. `auto` is client-only; the voice crate resolves it to a concrete code before the
// STT handshake.

/// Concrete-only theme catalog (excludes "auto"), used by both `auto_dark_theme` and `auto_light_theme`.
/// There is no dark/light filtering: the user can pair any theme with any system-appearance bucket.

/// Child settings shown inside the "Show contextual hints" group sub-sheet. Keys match the `[ui.contextual_hints]`
/// serde fields. The namespace keeps them globally unique: bare `plan_mode` collides with the plan-mode enum row.
const CONTEXTUAL_HINTS_CHILDREN: &[&str] = &[
    "contextual_hints.undo",
    "contextual_hints.plan_mode",
    "contextual_hints.image_input",
    "contextual_hints.send_now",
    "contextual_hints.small_screen",
    "contextual_hints.word_select",
    "contextual_hints.export_copy",
    "contextual_hints.ssh_wrap",
];

/// Build the catalog; called once at process start via `SettingsRegistry::defaults()`.
pub fn default_settings() -> Vec<SettingMeta> {
    // The shell schema defaults are the registry's source of truth
    let ui_default = UiConfig::default();

    vec![
        SettingMeta {
            key: "combine_queued_prompts",
            category: SettingCategory::Editor,
            owner: SettingOwner::Shared,
            label: "Combine queued prompts",
            description: "Merge consecutive plain follow-ups into one model turn \
                          (TUI shows one bubble each). Stops at bash, slash commands, \
                          cron, expanded skills, image follow-ups, or a row under edit. \
                          Default off; applies on local drain and shell promote.",
            keywords: &["queue", "combine", "batch", "follow-up", "merge", "pending"],
            kind: SettingKind::Bool {
                default: ui_default.combine_queued_prompts.unwrap_or(false),
            },
            restart_required: false,
            hidden_in_minimal: false,
        },
        SettingMeta {
            key: "follow_up_behavior",
            category: SettingCategory::Editor,
            owner: SettingOwner::Shared,
            label: "Follow-up behavior",
            description: "What to do with messages you send while a turn is \
                          running. Queue waits for the turn to finish; Steer \
                          injects them mid-turn at the next tool batch or \
                          model step. Default: Queue.",
            keywords: &[
                "queue",
                "steer",
                "interject",
                "follow-up",
                "followup",
                "send",
                "immediate",
            ],
            kind: SettingKind::Enum {
                default: ui_default.follow_up_behavior(),
                choices: FOLLOW_UP_BEHAVIOR_CHOICES,
                supports_preview: false,
            },
            restart_required: false,
            hidden_in_minimal: false,
        },
        SettingMeta {
            key: "confirm_before_rewind",
            category: SettingCategory::Editor,
            owner: SettingOwner::Shared,
            label: "Confirm before rewind",
            description: "Ask before rewinding conversation history. Turn off to rewind \
                          immediately when you pick a turn.",
            keywords: &["rewind", "confirm", "undo", "history", "ask", "prompt"],
            kind: SettingKind::Bool {
                default: ui_default.confirm_before_rewind_enabled(),
            },
            restart_required: false,
            hidden_in_minimal: false,
        },
        // SHELL-owned: persisted to `[ui].render_mermaid`, with a pager-side process-wide cache mirror (like `vim_mode`)
        // The default is pinned to "auto" by `defaults_match_ui_config_default`
        // Security-relevant: "always-approve" bypasses all permission prompts.
        // The modal reads live state from `PagerLocalSnapshot.yolo_mode` (not `ui.permission_mode`) to reflect Ctrl+O toggles immediately
        // SHELL-owned `[ui].remember_tool_approvals`. It gates the per-tool "Always allow …" prompt options.
        // `restart_required` because the value is resolved at permission-manager spawn (also fed by env/requirements/managed/remote settings)
        SettingMeta {
            key: "remember_tool_approvals",
            category: SettingCategory::Agent,
            owner: SettingOwner::Shell,
            label: "Remember tool approvals",
            description: "Show \"Always allow\" options in permission prompts so you can stop \
                          being re-asked about a specific command or tool. Applies in ask and \
                          Auto-review; Always-approve still skips all prompts. Restart required.",
            keywords: &[
                "permission",
                "approve",
                "approval",
                "always",
                "allow",
                "remember",
                "tool",
                "command",
                "kubectl",
                "ask",
                "again",
                "whitelist",
            ],
            kind: SettingKind::Bool {
                // The const is shared with the resolver, so the modal shows the effective default when the user layer is unset
                default: xai_grok_shell::util::config::DEFAULT_REMEMBER_TOOL_APPROVALS,
            },
            restart_required: true,
            hidden_in_minimal: false,
        },
        // PAGER-owned; default pinned by `defaults_match_pager_state`.
        SettingMeta {
            key: "multiline_mode",
            category: SettingCategory::Editor,
            owner: SettingOwner::Pager,
            label: "Multiline",
            description: "When on, Enter inserts a newline and Shift+Enter sends. Resets each session.",
            keywords: &["multiline", "newline", "input", "editor", "enter"],
            kind: SettingKind::Bool { default: false },
            restart_required: false,
            hidden_in_minimal: false,
        },
        // SHELL-owned. It reads from `pager.current_model_name` (not `cfg.models.default`) so the modal reflects `/model` switches.
        // The empty-string default means "no opinion": the shell's resolution applies
        SettingMeta {
            key: "default_model",
            category: SettingCategory::Models,
            owner: SettingOwner::Shell,
            label: "Default model",
            description: "Model used for new sessions. Changing this also switches the active session. Pick `(no override)` to clear.",
            keywords: &["model", "default", "agent", "llm", "grok", "switch"],
            kind: SettingKind::DynamicEnum {
                default: "",
                source: DynamicEnumSource::ActiveModelCatalog,
                supports_preview: false,
            },
            restart_required: false,
            hidden_in_minimal: false,
        },
        // SHELL-owned `[features].subagent_model_inheritance`, a registry feature row rather than a `[ui]` key
        // `restart_required` because each agent latches the mode when it is built; the row's value is the next-start resolution
        // Each `\n` starts a new line in the expanded detail (a Bool row never reaches the single-line sub-pane header)
        SettingMeta {
            key: "subagent_model_inheritance",
            category: SettingCategory::Models,
            owner: SettingOwner::Shell,
            label: "Subagent model inheritance",
            description: "On: Grok cannot set models for subagents\n\
                          Off: Grok may choose a different model for a subagent. Takes effect \
                          after restart.\n\
                          NOTE: This setting only applies when all models are xAI \
                          \"model_family\". You likely don't need to configure this setting.",
            keywords: &[
                "subagent",
                "subagents",
                "subagent model",
                "same model",
                "model",
                "parent",
                "inherit",
                "inheritance",
                "picker",
                "argument",
                "task",
                "spawn",
                "xai",
                "features",
            ],
            kind: SettingKind::Bool {
                default: Feature::SubagentModelInheritance.default_enabled(),
            },
            restart_required: true,
            hidden_in_minimal: false,
        },
        // SHARED. `u16` in UiConfig, widened to `i64` for registry.
        // Width changes apply on the next render frame.
        // SHELL-owned: `[ui].show_thinking_blocks` with a process-wide cache. Default OFF.
        SettingMeta {
            key: "show_thinking_blocks",
            category: SettingCategory::Appearance,
            owner: SettingOwner::Shell,
            label: "Show thinking blocks",
            description: "Show agent thinking/reasoning blocks in the scrollback while streaming.",
            keywords: &[
                "thinking",
                "reasoning",
                "thoughts",
                "blocks",
                "show",
                "hide",
            ],
            kind: SettingKind::Bool {
                default: ui_default.show_thinking_blocks.unwrap_or(false),
            },
            restart_required: false,
            hidden_in_minimal: false,
        },
        // SHELL-owned: `[ui].prompt_suggestions` with a process-wide cache. Default ON.
        // The `GROK_PROMPT_SUGGESTIONS` env var overrides at runtime.
        SettingMeta {
            key: "prompt_suggestions",
            category: SettingCategory::Editor,
            owner: SettingOwner::Shell,
            label: "Prompt suggestions",
            description: "After each turn, predict your likely next prompt and show it as \
                          ghost text in the input (Tab to accept). Uses a small model call \
                          per turn.",
            keywords: &[
                "prompt",
                "suggestion",
                "suggestions",
                "autocomplete",
                "ghost",
                "tab",
                "predict",
                "next",
            ],
            kind: SettingKind::Bool {
                default: ui_default.prompt_suggestions.unwrap_or(true),
            },
            restart_required: false,
            hidden_in_minimal: false,
        },
        // PAGER-owned, persisted to `[scrollback.scroll].respect_manual_folds` in pager.toml (NOT config.toml)
        // The live value is the appearance config (`AppView::set_appearance` fans changes out to every agent)
        // The flag is read at use time, so no restart
        // SHELL-owned: `[ui].group_tool_verbs` with a process-wide cache. Default ON.
        // SHELL-owned: `[ui].collapsed_edit_blocks` with a process-wide cache
        // Default OFF (rollout flag; remote settings / managed config can enable).
        // SHELL-owned: `[ui.display_refresh].auto_cadence_enabled`. Restart-required (cadence pinned at startup); hidden in minimal.
        // SHELL-owned, persisted to `[ui].scroll_speed` in config.toml.
        // SHELL-owned `auto` | `wheel` | `trackpad` on `[ui].scroll_mode`.
        // SHELL-owned, persisted to `[ui].scroll_lines`. One knob covers BOTH wheel and trackpad lines-per-tick.
        // The registered default 3 matches most terminal profiles
        // Until the user first commits a value, the per-terminal profile stays in charge (an unset cache means no override)
        // SHELL-owned: `[ui].invert_scroll` with a process-wide cache. Default OFF.
        // SHELL-owned `flash` | `hold` | `word_select` on `[ui].keep_text_selection`. The compile-time default is `flash`.
        // The default can be set remotely via the `keep_text_selection_default` soft-default
        // That staged rollout applies at startup and is not reflected in this static default
        // SHELL-owned. Do not put "telemetry" in keywords: that word is the config-file analytics toggle (Monitoring /
        // Configuration docs).
        // SHELL-owned, persisted to `[ui].default_selected_permission` in config.toml. Canonical
        // `always_allow_all_sessions` (the effective default) lands the first prompt's cursor on the enable-always-approve
        // row.
        // SHELL-owned `[toolset.ask_user_question].timeout_enabled`. `restart_required` because the value is resolved when
        // an agent is built, like `remember_tool_approvals`.
        SettingMeta {
            key: "toolset.ask_user_question.timeout_enabled",
            category: SettingCategory::Agent,
            owner: SettingOwner::Shell,
            label: "Ask-Question timeout",
            description: "When on, the ask_user_question tool will time out after a set period \
                          of time instead of infinitely blocking.",
            keywords: &[
                "ask",
                "question",
                "questionnaire",
                "timeout",
                "ask_user_question",
                "block",
                "wait",
                "forever",
                "tool",
            ],
            kind: SettingKind::Bool {
                default: ask_user_question::DEFAULT_ASK_USER_QUESTION_TIMEOUT_ENABLED,
            },
            restart_required: true,
            hidden_in_minimal: false,
        },
        // SHELL-owned startup-time settings (restart_required: true).
        // The running pager doesn't re-read these mid-session.
        // Contextual hints: one Advanced row that opens a sub-sheet of per-tip toggles
        // It applies live (restart_required: false); the group carries no value and its children are hidden from the top-level list
        // SHELL-owned, persisted to `[ui].hunk_tracker_mode`. Restart-required: the mode is read once when the session connects.
        // SHELL-owned, persisted to `[ui].voice_keybind_enabled`. Default ON: `None` (inherit) reads as `true`.
        // Off disables only the Ctrl+Space / F8 chord; `/voice` (and Esc / the recording-row `[stop]`) keep working
        // SHELL-owned, persisted to `[ui].voice_capture_mode`
        // The `hold` choice is hidden on terminals without key-release reporting (see `effective_enum_choices`)
        // It falls back to `toggle` at runtime
        // SHELL-owned, persisted to `[ui].voice_stt_language`. Applied live to the next voice capture (no restart).
        // Default English; System (`auto`) follows the process locale when it maps to a Grok STT language
        // The catalog is the official STT languages (see xai_grok_voice::STT_LANGUAGES)
        // Contextual-hint children (hidden from the top-level list; reached via the group sub-sheet)
        // Default ON: `None` (inherit) reads as `true`
        // Only the CLI flag (`--todo-gate`) is wired. Those arms don't yet have a place to land. `restart_required: false`
        // because the config-reloader rebroadcasts UI changes.
    ]
}
