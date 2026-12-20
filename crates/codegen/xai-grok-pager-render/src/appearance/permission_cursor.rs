//! Single home for everything that decides which row the approval menu highlights when the agent asks for permission:
//!
//! - [`DefaultSelectedPermission`], the value type (maps to and from config strings and ACP kinds),
//! - the process-wide caches (the configured value and the sticky last-used kind),
//! - [`resolve_initial_cursor`], the one function the ACP handler calls when queueing a prompt.
//!
//! This is deliberately not in `views::permission_view` (a renderer) or `appearance::cache` (generic bool/u8 setting caches).
//! The type and its state live together here, and the cache module (hot in the render path) does not depend upward on the view layer.

use std::cell::Cell;

use agent_client_protocol as acp;

/// Persisted as `[ui].default_selected_permission`. Steers only the first prompt; later prompts stick to the last-used kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultSelectedPermission {
    /// One-shot "Yes, proceed" row (also the fallback for unset/unrecognized config values).
    AllowOnce,
    /// The prompt-scoped always-allow row ("Always allow this command" / tool / domain / edit-session).
    AllowCommandAlways,
    Reject,
}

impl DefaultSelectedPermission {
    /// The single canonical config.toml / registry string for this variant.
    pub const fn as_canonical(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowCommandAlways => "allow_command_always",
            Self::Reject => "reject",
        }
    }

    /// Display label for the settings picker and the change toast.
    pub const fn display(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow once",
            Self::AllowCommandAlways => "Always allow this command",
            Self::Reject => "Reject",
        }
    }

    /// Parse a config.toml / registry value (trimmed, case-insensitive).
    /// Unset, legacy `"always_allow_all_sessions"`, or unrecognised values default to [`AllowOnce`](Self::AllowOnce).
    pub fn from_config_value(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow_command_always" => Self::AllowCommandAlways,
            "reject" => Self::Reject,
            _ => Self::AllowOnce,
        }
    }

    pub fn matches_kind(self, kind: &acp::PermissionOptionKind) -> bool {
        matches!(
            (self, kind),
            (Self::AllowOnce, acp::PermissionOptionKind::AllowOnce)
                | (
                    Self::AllowCommandAlways,
                    acp::PermissionOptionKind::AllowAlways
                )
                | (
                    Self::Reject,
                    acp::PermissionOptionKind::RejectOnce | acp::PermissionOptionKind::RejectAlways
                )
        )
    }

    pub fn from_kind(kind: &acp::PermissionOptionKind) -> Self {
        match kind {
            acp::PermissionOptionKind::AllowOnce => Self::AllowOnce,
            acp::PermissionOptionKind::AllowAlways => Self::AllowCommandAlways,
            acp::PermissionOptionKind::RejectOnce | acp::PermissionOptionKind::RejectAlways => {
                Self::Reject
            }
            _ => Self::Reject,
        }
    }
}

thread_local! {
    static CONFIG_CURRENT: Cell<DefaultSelectedPermission> =
        const { Cell::new(DefaultSelectedPermission::AllowOnce) };
    static CONFIG_LOADED: Cell<bool> = const { Cell::new(false) };
}

/// Env `GROK_DEFAULT_SELECTED_PERMISSION`, then `[ui].default_selected_permission`, then `AllowOnce`.
pub fn load_default_selected_permission() -> DefaultSelectedPermission {
    CONFIG_LOADED.with(|loaded| {
        if !loaded.get() {
            let resolved = std::env::var("GROK_DEFAULT_SELECTED_PERMISSION")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|s| DefaultSelectedPermission::from_config_value(&s))
                .or_else(|| {
                    load_string_from_effective_config("default_selected_permission")
                        .map(|s| DefaultSelectedPermission::from_config_value(&s))
                })
                .unwrap_or(DefaultSelectedPermission::AllowOnce);
            CONFIG_CURRENT.with(|c| c.set(resolved));
            loaded.set(true);
        }
    });
    CONFIG_CURRENT.with(Cell::get)
}

/// Replace the cached configured value (optimistic update from the settings modal, or rollback on persist failure).
pub fn set_default_selected_permission(value: DefaultSelectedPermission) {
    CONFIG_CURRENT.with(|c| c.set(value));
    CONFIG_LOADED.with(|l| l.set(true));
}

/// Eagerly seed the configured-value cache at startup (called by `appearance::cache::prime`).
pub fn prime() {
    let _ = load_default_selected_permission();
}

thread_local! {
    static LAST_USED: Cell<Option<DefaultSelectedPermission>> = const { Cell::new(None) };
}

/// The kind the user last confirmed this session, or `None` if nothing confirmed yet.
pub fn last_used_permission() -> Option<DefaultSelectedPermission> {
    LAST_USED.with(Cell::get)
}

/// Record the kind the user just confirmed.
pub fn set_last_used_permission(kind: DefaultSelectedPermission) {
    LAST_USED.with(|c| c.set(Some(kind)));
}

/// Sticky last-used, then configured default, then `AllowOnce`, else index 0.
pub fn resolve_initial_cursor(options: &[acp::PermissionOption]) -> usize {
    let target = last_used_permission().unwrap_or_else(load_default_selected_permission);
    if let Some(idx) = options.iter().position(|o| target.matches_kind(&o.kind)) {
        return idx;
    }
    options
        .iter()
        .position(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
        .unwrap_or(0)
}

/// Read a `[ui].<key>` string from the shell's layered effective config.
/// Returns `None` when the key is absent or not a string.
fn load_string_from_effective_config(key: &str) -> Option<String> {
    let root = xai_grok_config::load_effective_config_disk_only().ok()?;
    root.get("ui")?
        .get(key)?
        .as_str()
        .map(std::string::ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(id: &str, kind: acp::PermissionOptionKind) -> acp::PermissionOption {
        acp::PermissionOption::new(acp::PermissionOptionId::new(id), id.to_owned(), kind)
    }

    #[test]
    fn from_config_value_accepts_one_canonical_per_variant() {
        assert_eq!(
            DefaultSelectedPermission::from_config_value("allow_once"),
            DefaultSelectedPermission::AllowOnce
        );
        assert_eq!(
            DefaultSelectedPermission::from_config_value("  ALLOW_COMMAND_ALWAYS  "),
            DefaultSelectedPermission::AllowCommandAlways
        );
        assert_eq!(
            DefaultSelectedPermission::from_config_value("reject"),
            DefaultSelectedPermission::Reject
        );
        // Legacy always_allow_all_sessions, empty, and garbage collapse to AllowOnce.
        assert_eq!(
            DefaultSelectedPermission::from_config_value("always_allow_all_sessions"),
            DefaultSelectedPermission::AllowOnce
        );
        assert_eq!(
            DefaultSelectedPermission::from_config_value(""),
            DefaultSelectedPermission::AllowOnce
        );
        assert_eq!(
            DefaultSelectedPermission::from_config_value("bogus"),
            DefaultSelectedPermission::AllowOnce
        );
    }

    #[test]
    fn canonical_round_trips() {
        for variant in [
            DefaultSelectedPermission::AllowOnce,
            DefaultSelectedPermission::AllowCommandAlways,
            DefaultSelectedPermission::Reject,
        ] {
            assert_eq!(
                DefaultSelectedPermission::from_config_value(variant.as_canonical()),
                variant,
            );
            assert!(!variant.display().is_empty());
        }
    }

    #[test]
    fn matches_kind_targets_the_right_rows() {
        use DefaultSelectedPermission as P;
        assert!(P::AllowOnce.matches_kind(&acp::PermissionOptionKind::AllowOnce));
        assert!(P::AllowCommandAlways.matches_kind(&acp::PermissionOptionKind::AllowAlways));
        assert!(!P::AllowCommandAlways.matches_kind(&acp::PermissionOptionKind::AllowOnce));
        assert!(P::Reject.matches_kind(&acp::PermissionOptionKind::RejectOnce));
        assert!(P::Reject.matches_kind(&acp::PermissionOptionKind::RejectAlways));
    }

    #[test]
    fn from_kind_is_total_and_collapses_reject() {
        assert_eq!(
            DefaultSelectedPermission::from_kind(&acp::PermissionOptionKind::AllowOnce),
            DefaultSelectedPermission::AllowOnce
        );
        assert_eq!(
            DefaultSelectedPermission::from_kind(&acp::PermissionOptionKind::AllowAlways),
            DefaultSelectedPermission::AllowCommandAlways
        );
        assert_eq!(
            DefaultSelectedPermission::from_kind(&acp::PermissionOptionKind::RejectOnce),
            DefaultSelectedPermission::Reject
        );
        assert_eq!(
            DefaultSelectedPermission::from_kind(&acp::PermissionOptionKind::RejectAlways),
            DefaultSelectedPermission::Reject
        );
    }

    #[test]
    fn last_used_round_trips() {
        std::thread::spawn(|| {
            assert_eq!(last_used_permission(), None);
            set_last_used_permission(DefaultSelectedPermission::AllowCommandAlways);
            assert_eq!(
                last_used_permission(),
                Some(DefaultSelectedPermission::AllowCommandAlways)
            );
            set_last_used_permission(DefaultSelectedPermission::Reject);
            assert_eq!(
                last_used_permission(),
                Some(DefaultSelectedPermission::Reject)
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    fn resolve_unset_lands_on_allow_once() {
        std::thread::spawn(|| {
            set_default_selected_permission(DefaultSelectedPermission::AllowOnce);
            let options = [
                opt("allow-once", acp::PermissionOptionKind::AllowOnce),
                opt("reject-once", acp::PermissionOptionKind::RejectOnce),
                opt("reject-always", acp::PermissionOptionKind::RejectAlways),
            ];
            assert_eq!(resolve_initial_cursor(&options), 0);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn resolve_sticky_reject_lands_on_reject_always_only_prompt() {
        std::thread::spawn(|| {
            set_default_selected_permission(DefaultSelectedPermission::AllowOnce);
            set_last_used_permission(DefaultSelectedPermission::Reject);
            let options = [
                opt("allow-once", acp::PermissionOptionKind::AllowOnce),
                opt("reject-always", acp::PermissionOptionKind::RejectAlways),
            ];
            assert_eq!(resolve_initial_cursor(&options), 1);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn unmatched_concrete_target_degrades_to_allow_once() {
        std::thread::spawn(|| {
            set_last_used_permission(DefaultSelectedPermission::AllowCommandAlways);
            let options = [
                opt("allow-once", acp::PermissionOptionKind::AllowOnce),
                opt("reject-once", acp::PermissionOptionKind::RejectOnce),
                opt(
                    "reject-always-command",
                    acp::PermissionOptionKind::RejectAlways,
                ),
            ];
            assert_eq!(resolve_initial_cursor(&options), 0);
        })
        .join()
        .unwrap();
    }
}
