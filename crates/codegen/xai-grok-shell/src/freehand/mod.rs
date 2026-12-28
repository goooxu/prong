//! Flat session management & minimal Bitter-Lesson runtime for Prong's default mode
//! (`~/.prong/sessions/`) and upstream FreeHand compatibility (`--freehand`, `~/.freehand/sessions/`).
//!
//! Coexists with Prong's Grok-compatible JSONL session manager (`--grok`, `~/.grok/sessions/`):
//! - default (`prong`, no flag): Prong native mode (`$PRONG_HOME/sessions/`, default `~/.prong/sessions/`) —
//!   FreeHand's transparent Bitter-Lesson runtime upgraded with Grok's 17 pure-local tools and full security review.
//! - `--grok`: `$GROK_HOME/sessions/` (default `~/.grok/sessions/`; or `$PRONG_HOME/grok/sessions/`
//!   when only `PRONG_HOME` is explicitly set for isolated runs)
//! - `--freehand`: `$FREEHAND_HOME/sessions/` (default `~/.freehand/sessions/`; or `$PRONG_HOME/freehand/sessions/`
//!   when only `PRONG_HOME` is explicitly set for isolated runs)

pub(crate) mod acp_bridge;
pub use acp_bridge::SessionTurnControl;
pub mod compaction;
pub mod prong_tools;
pub mod runtime;
pub mod snapshots;
pub mod store;

use crate::agent::config::{Config as AgentConfig, ModelEntry, resolve_model_list};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Session management mode selectable via CLI (`--grok` / `--freehand` / `--session-mode`),
/// env `PRONG_SESSION_MODE`, or `[session] mode = ...` in `~/.prong/config.toml`.
/// Defaults to [`SessionMode::Prong`] when omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    /// Default Prong mode (`~/.prong/sessions/`): FreeHand's transparent flat-session Bitter-Lesson
    /// runtime upgraded with Grok's 17 pure-local tools and full Auto-review security gate.
    #[default]
    Prong,
    /// Grok-compatible harness-managed JSONL sessions (`~/.grok/sessions/<cwd>/<uuid>/`) & 17-tool coding runtime.
    Grok,
    /// FreeHand-compatible flat session storage (`~/.freehand/sessions/<id>/`),
    /// model-editable `transcript.json`, per-turn context meter, single `bash` tool,
    /// external `git` `snapshots.git` rewind, and `.state/session.lock`.
    Freehand,
}

impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prong => "prong",
            Self::Grok => "grok",
            Self::Freehand => "freehand",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "prong" => Some(Self::Prong),
            "grok" => Some(Self::Grok),
            "freehand" => Some(Self::Freehand),
            _ => None,
        }
    }

    /// True for modes powered by the flat-session FreeHand runtime (`Prong` default and `--freehand`).
    pub fn uses_freehand_runtime(self) -> bool {
        matches!(self, Self::Prong | Self::Freehand)
    }

    /// True only for Prong's default 17-tool + security-review mode (`~/.prong/sessions/`).
    pub fn is_prong_default(self) -> bool {
        matches!(self, Self::Prong)
    }
}

use std::sync::atomic::{AtomicU8, Ordering};

const CLI_MODE_UNSET: u8 = 0;
const CLI_MODE_GROK: u8 = 1;
const CLI_MODE_FREEHAND: u8 = 2;
const CLI_MODE_PRONG: u8 = 3;

static CLI_SESSION_MODE: AtomicU8 = AtomicU8::new(CLI_MODE_UNSET);

/// Record the process-wide session mode once at startup so every subsystem
/// (`MvpAgent`, pre-ACP resume pinning, `export` CLI, TUI hints) resolves identically.
pub fn set_cli_session_mode(mode: SessionMode) {
    let v = match mode {
        SessionMode::Prong => CLI_MODE_PRONG,
        SessionMode::Grok => CLI_MODE_GROK,
        SessionMode::Freehand => CLI_MODE_FREEHAND,
    };
    CLI_SESSION_MODE.store(v, Ordering::Relaxed);
}

fn process_cli_session_mode() -> Option<SessionMode> {
    match CLI_SESSION_MODE.load(Ordering::Relaxed) {
        CLI_MODE_PRONG => Some(SessionMode::Prong),
        CLI_MODE_GROK => Some(SessionMode::Grok),
        CLI_MODE_FREEHAND => Some(SessionMode::Freehand),
        _ => None,
    }
}

/// Resolve effective session mode with precedence:
/// explicit override > CLI `--grok`/`--freehand`/`--session-mode` > `PRONG_SESSION_MODE` env var >
/// `[session] mode` in `config.toml` > [`SessionMode::Prong`] (default).
pub fn resolve_session_mode(
    cli_override: Option<SessionMode>,
    agent_config: &AgentConfig,
) -> SessionMode {
    if let Some(mode) = cli_override.or_else(process_cli_session_mode) {
        return mode;
    }
    if let Ok(env_val) = std::env::var("PRONG_SESSION_MODE")
        && let Some(mode) = SessionMode::parse_str(&env_val)
    {
        return mode;
    }
    agent_config.session.mode.unwrap_or(SessionMode::Prong)
}

/// Resolve effective session mode before an `AgentConfig` is loaded (fast path for CLI/resume helpers).
pub fn effective_session_mode_fast(cli_override: Option<SessionMode>) -> SessionMode {
    if let Some(mode) = cli_override.or_else(process_cli_session_mode) {
        return mode;
    }
    if let Ok(env_val) = std::env::var("PRONG_SESSION_MODE")
        && let Some(mode) = SessionMode::parse_str(&env_val)
    {
        return mode;
    }
    crate::config::load_agent_config_disk_only()
        .ok()
        .and_then(|c| c.session.mode)
        .unwrap_or(SessionMode::Prong)
}

/// FreeHand-compatible session `config.json` schema (`provider`, `model`, `api_base`,
/// `workdir`, `auth`, `api_key_env`, `reasoning_effort`, `context_window`, `bash_timeout_s`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreehandEndpointConfig {
    #[serde(default = "default_provider")]
    pub provider: String,
    pub model: String,
    #[serde(rename = "api_base", alias = "base_url")]
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default = "default_auth")]
    pub auth: String,
    #[serde(default, skip_serializing)]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional dynamic command credential provider (`[auth_provider.<name>]`), resolved only
    /// from trusted user/system config layers; never serialized into session `config.json`.
    #[serde(skip)]
    pub auth_provider: Option<xai_grok_login::AuthProviderRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default = "default_bash_timeout_s")]
    pub bash_timeout_s: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_headers: Vec<(String, String)>,
    /// Optional model/global general retry ceiling (total attempts; aligns with `--grok` `max_retries`).
    #[serde(skip)]
    pub max_retries: Option<u32>,
    /// Optional model/global HTTP 429 total-attempt ceiling (aligns with `--grok` `rate_limit_retry_threshold`).
    #[serde(skip)]
    pub rate_limit_retry_threshold: Option<u32>,
    /// Preserve any additional upstream FreeHand `config.json` fields losslessly.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_provider() -> String {
    "openai-responses".to_string()
}

fn default_auth() -> String {
    "api_key".to_string()
}

fn default_bash_timeout_s() -> u64 {
    120
}

/// Trim surrounding whitespace and validate that a resolved API key / bearer token contains
/// only printable non-whitespace ASCII characters before handing it to HTTP headers.
/// Errors name only `source_label` and never include the secret value (aligned with upstream FreeHand #677).
pub fn validate_bearer_token(raw: &str, source_label: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        anyhow::bail!(
            "Invalid API key from {source_label}; check the value for unexpected whitespace or non-ASCII characters."
        );
    }
    Ok(trimmed.to_string())
}

impl FreehandEndpointConfig {
    /// Resolve static bearer token and its diagnostic source label (without exposing the secret).
    fn resolve_static_bearer_with_source(&self) -> Option<(String, String)> {
        if let Some(ref key) = self.api_key
            && !key.trim().is_empty()
        {
            return Some((key.trim().to_string(), "api_key".to_string()));
        }
        if let Some(ref env_name) = self.api_key_env
            && let Ok(val) = std::env::var(env_name)
            && !val.trim().is_empty()
        {
            return Some((val.trim().to_string(), format!("env_key '{env_name}'")));
        }
        if self.auth_provider.is_none() && !self.is_custom_endpoint() {
            for candidate in ["OPENAI_API_KEY"] {
                if let Ok(val) = std::env::var(candidate)
                    && !val.trim().is_empty()
                {
                    return Some((val.trim().to_string(), format!("env_key '{candidate}'")));
                }
            }
        }
        None
    }

    /// Resolve static bearer token synchronously (env/inline key; does not invoke `auth_provider`).
    pub fn resolve_bearer(&self) -> Option<String> {
        self.resolve_static_bearer_with_source()
            .map(|(tok, _)| tok)
    }

    /// Resolve active bearer token asynchronously, invoking `[auth_provider.<name>]`
    /// (with TTL cache) when configured and no static `api_key`/`env_key` shadows it.
    pub async fn resolve_bearer_async(&self) -> anyhow::Result<Option<String>> {
        if let Some((raw, source)) = self.resolve_static_bearer_with_source() {
            return validate_bearer_token(&raw, &source).map(Some);
        }
        if let Some(ref provider) = self.auth_provider {
            let source = format!("auth_provider '{}'", provider.name);
            match provider.ensure_fresh_token(None).await {
                xai_grok_login::ProviderRefreshOutcome::Rotated(token) => {
                    return validate_bearer_token(&token, &source).map(Some);
                }
                xai_grok_login::ProviderRefreshOutcome::Unchanged => {
                    if let Some(tok) = provider.cached_token() {
                        return validate_bearer_token(&tok, &source).map(Some);
                    }
                    anyhow::bail!(
                        "auth_provider '{}' returned no cached token",
                        provider.name
                    );
                }
                xai_grok_login::ProviderRefreshOutcome::Unusable => {
                    anyhow::bail!(
                        "auth_provider '{}' is missing or unusable in trusted config",
                        provider.name
                    );
                }
                xai_grok_login::ProviderRefreshOutcome::MintFailed => {
                    anyhow::bail!(
                        "auth_provider '{}' command failed to mint a token",
                        provider.name
                    );
                }
            }
        }
        Ok(None)
    }

    /// On HTTP 401, attempt a single re-mint via `[auth_provider.<name>]` (`GROK_AUTH_EXPIRED=1`).
    pub async fn recover_rejected_bearer(&self, rejected: &str) -> Option<String> {
        let provider = self.auth_provider.as_ref()?;
        let fresh = provider.recover_rejected_token(rejected).await?;
        validate_bearer_token(&fresh, &format!("auth_provider '{}'", provider.name)).ok()
    }

    /// True for self-hosted / custom endpoints that may run keyless.
    pub fn is_custom_endpoint(&self) -> bool {
        !self.base_url.is_empty()
            && !self.base_url.contains("api.x.ai")
            && !self.base_url.contains("grok.com")
    }

    /// Redacted copy bound to `cwd` safe to persist in `config.json` (upstream FreeHand format).
    pub fn sanitized_for_disk(&self, cwd: &std::path::Path) -> Self {
        let mut copy = self.clone();
        copy.api_key = None;
        copy.auth_provider = None;
        copy.workdir = Some(cwd.to_string_lossy().to_string());
        if copy.provider.is_empty() {
            copy.provider = default_provider();
        }
        if copy.auth.is_empty() {
            copy.auth = default_auth();
        }
        copy
    }
}

/// Resolve model & endpoint settings for flat-session modes (`prong` default and `--freehand`)
/// using a pre-resolved model catalog (including dynamically fetched `/v1/models` entries).
pub fn resolve_endpoint_config_with_catalog(
    agent_config: &AgentConfig,
    catalog: &indexmap::IndexMap<String, ModelEntry>,
    cli_model: Option<&str>,
    cli_effort: Option<&str>,
) -> FreehandEndpointConfig {
    let chosen_key = cli_model
        .map(str::to_owned)
        .or_else(|| agent_config.default_model_override.clone())
        .or_else(|| agent_config.models.default.clone())
        .or_else(|| catalog.keys().next().cloned())
        .unwrap_or_else(|| "grok-4".to_string());

    let entry: ModelEntry = catalog
        .get(&chosen_key)
        .cloned()
        .or_else(|| {
            catalog
                .values()
                .find(|m| m.info.model == chosen_key)
                .cloned()
        })
        .unwrap_or_else(|| ModelEntry::fallback(&chosen_key, &agent_config.endpoints));

    let base_url = entry
        .api_base_url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or(&entry.info.base_url)
        .trim_end_matches('/')
        .to_string();

    let api_key = entry.own_credential();
    let auth_provider = entry.effective_auth_provider().cloned();
    let api_key_env = entry.env_key.as_ref().and_then(|ek| {
        let names = ek.names();
        names
            .iter()
            .find(|n| std::env::var(n).ok().is_some_and(|v| !v.trim().is_empty()))
            .or_else(|| names.first())
            .map(|s| (*s).to_owned())
    });

    let reasoning_effort = cli_effort
        .map(str::to_owned)
        .or_else(|| entry.info.reasoning_effort.map(|e| e.to_string()))
        .or_else(|| {
            agent_config
                .models
                .default_reasoning_effort
                .map(|e| e.to_string())
        });

    let context_window = Some(entry.info.context_window.get());

    let mut extra_headers: Vec<(String, String)> = agent_config
        .models
        .extra_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in &entry.info.extra_headers {
        if let Some(slot) = extra_headers
            .iter_mut()
            .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
        {
            slot.1 = v.clone();
        } else {
            extra_headers.push((k.clone(), v.clone()));
        }
    }

    FreehandEndpointConfig {
        provider: default_provider(),
        model: entry.info.model.clone(),
        base_url,
        workdir: None,
        auth: default_auth(),
        api_key,
        api_key_env,
        auth_provider,
        reasoning_effort,
        context_window,
        bash_timeout_s: default_bash_timeout_s(),
        extra_headers,
        max_retries: entry.info.max_retries,
        rate_limit_retry_threshold: entry.info.rate_limit_retry_threshold,
        extra: BTreeMap::new(),
    }
}

/// Resolve model & endpoint settings for FreeHand mode from Prong's `AgentConfig`.
pub fn resolve_endpoint_config(
    agent_config: &AgentConfig,
    cli_model: Option<&str>,
    cli_effort: Option<&str>,
) -> FreehandEndpointConfig {
    let catalog = resolve_model_list(agent_config, None);
    resolve_endpoint_config_with_catalog(agent_config, &catalog, cli_model, cli_effort)
}

/// Resolve the Grok session home directory (compatible with upstream `xai-org/grok-build`):
/// 1. `$GROK_HOME` if set and non-empty
/// 2. `$PRONG_HOME/grok` if `PRONG_HOME` is explicitly set (keeps isolated/test runs hermetic)
/// 3. `~/.grok` (exact upstream `grok-build` default home, so sessions live in `~/.grok/sessions/`)
pub fn grok_session_home() -> PathBuf {
    if let Ok(gh) = std::env::var("GROK_HOME")
        && !gh.trim().is_empty()
    {
        PathBuf::from(gh)
    } else if let Ok(ph) = std::env::var("PRONG_HOME")
        && !ph.trim().is_empty()
    {
        PathBuf::from(ph).join("grok")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".grok")
    } else {
        PathBuf::from(".grok")
    }
}

/// Resolve the FreeHand home directory (pure path computation; no filesystem side effects).
/// Precedence (compatible with upstream `microsoft/FreeHand`):
/// 1. `$FREEHAND_HOME` if set and non-empty
/// 2. `$PRONG_HOME/freehand` if `PRONG_HOME` is explicitly set (keeps isolated/test runs hermetic)
/// 3. `~/.freehand` (exact upstream FreeHand default home)
pub fn freehand_home() -> PathBuf {
    if let Ok(fh) = std::env::var("FREEHAND_HOME")
        && !fh.trim().is_empty()
    {
        PathBuf::from(fh)
    } else if let Ok(gh) = std::env::var("PRONG_HOME")
        && !gh.trim().is_empty()
    {
        PathBuf::from(gh).join("freehand")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".freehand")
    } else {
        PathBuf::from(".freehand")
    }
}

/// Ensure a FreeHand home/parent directory exists with owner-only `0700` permissions on Unix.
/// Called only on write paths so read-only commands (`sessions list`) never create directories.
pub fn ensure_private_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::create_dir_all(dir).is_ok() {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::create_dir_all(dir);
    }
}

/// Resolve the Prong native home directory (`$PRONG_HOME`, default `~/.prong`).
pub fn prong_home() -> PathBuf {
    if let Ok(ph) = std::env::var("PRONG_HOME")
        && !ph.trim().is_empty()
    {
        PathBuf::from(ph)
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".prong")
    } else {
        PathBuf::from(".prong")
    }
}

/// Root directory for Prong default-mode sessions (`$PRONG_HOME/sessions`, default `~/.prong/sessions`).
pub fn prong_sessions_root() -> PathBuf {
    prong_home().join("sessions")
}

/// Root directory for Prong default-mode workspace snapshots (`$PRONG_HOME/snapshots`).
pub fn prong_snapshots_root() -> PathBuf {
    prong_home().join("snapshots")
}

/// Root directory for FreeHand sessions (`$FREEHAND_HOME/sessions`, default `~/.freehand/sessions`).
pub fn freehand_sessions_root() -> PathBuf {
    freehand_home().join("sessions")
}

/// Root directory for shared external-git workspace snapshots (`$FREEHAND_HOME/snapshots`).
pub fn freehand_snapshots_root() -> PathBuf {
    freehand_home().join("snapshots")
}

/// Flat-session root for the requested mode (`~/.prong/sessions/` for `Prong`, `~/.freehand/sessions/` for `Freehand`).
pub fn flat_sessions_root_for(mode: SessionMode) -> PathBuf {
    match mode {
        SessionMode::Prong => prong_sessions_root(),
        SessionMode::Freehand => freehand_sessions_root(),
        SessionMode::Grok => grok_session_home().join("sessions"),
    }
}

/// Snapshot store root for the requested flat-session mode (`~/.prong/snapshots/` for `Prong`, `~/.freehand/snapshots/` for `Freehand`).
pub fn flat_snapshots_root_for(mode: SessionMode) -> PathBuf {
    match mode {
        SessionMode::Prong => prong_snapshots_root(),
        SessionMode::Freehand => freehand_snapshots_root(),
        SessionMode::Grok => grok_session_home().join("snapshots"),
    }
}
