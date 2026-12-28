# Upstream Sync Guide: Changes Relative to `xai-org/grok-build`

This document tracks every structural, behavioral, and file-level divergence between **Prong** (`prong`) and upstream [`xai-org/grok-build`](https://github.com/xai-org/grok-build), so future upstream updates can be cherry-picked or rebased systematically.

---

## 1. Upstream Baseline

- **Upstream repository:** `https://github.com/xai-org/grok-build` (`origin`)
- **Base commit:** `2bdd1d6a6369` (`Synced from monorepo`)
- **Prong branch snapshot:** `main` (`v0.1.9`, PRs #1–#72 merged)
- **Overall delta (`origin/main..main`):** ~1,870 files changed, ~-651k net lines (+27.1k / -678.1k); workspace members reduced from 107 → 82 (25 removed); `xai-grok-pager-bin` dependency graph trimmed of all `xai-computer-hub-*`, `xai-grok-egress-proxy`, and remote workspace client crates (zero `protoc`, zero C Git/SQLite/GUI/OTEL libraries).

---

## 2. Physically Deleted Workspace Members (25 removed from `Cargo.toml`)

All removed from root `Cargo.toml` and deleted from disk; drop any upstream changes touching these paths during sync:

- `crates/build/xai-proto-build` (eliminated `protoc` / `tonic` / `prost` build requirement)
- `crates/codegen/ptyctl`, `crates/codegen/ptyctl-cli`
- `crates/codegen/xai-gix-status`
- `crates/codegen/xai-grok-active-sessions` (physically deleted; eliminates `active_sessions.{json,lock}` disk churn on idle startup)
- `crates/codegen/xai-grok-diag-server`
- `crates/codegen/xai-grok-egress-proxy` (physically deleted; zero callers after removing daemon `sandbox/`)
- `crates/codegen/xai-grok-lifecycle`
- `crates/codegen/xai-grok-mermaid`
- `crates/codegen/xai-grok-pager-pty-harness`
- `crates/codegen/xai-grok-plugin-marketplace`
- `crates/codegen/xai-grok-secrets`
- `crates/codegen/xai-grok-test-support`
- `crates/codegen/xai-grok-workspace-client` (physically deleted; remote Hub proxy client removed)
- `crates/codegen/xai-grok-workspace-daemon`
- `crates/codegen/xai-mixpanel`
- `crates/codegen/xai-sqlite-journal`
- `crates/codegen/xai-workflow`
- `crates/common/xai-computer-hub-core` (physically deleted; replaced by 130-LOC local `LocalRegistry` in `xai-grok-tools/src/registry/local_dispatch.rs`)
- `crates/common/xai-computer-hub-mcp-adapter`
- `crates/common/xai-computer-hub-sdk` (physically deleted along with `hub_gate`, `hub_permission`, `hub_server`, `hub.rs`, `hub_auth`, `host_kind`, and daemon `sandbox/`)
- `third_party/dagre_rust`, `third_party/graphlib_rust`, `third_party/mermaid-to-svg`, `third_party/ordered_hashmap` (Mermaid SVG rendering stack)

*(Several additional auxiliary crates/tests were removed or emptied in PR #1; always resolve upstream deletions in favor of Prong's trimmed workspace.)*

---

## 3. Hollowed / No-Op Stub Crates (Retained Only for Type Signatures)

These crates remain in the workspace so `xai-grok-shell` and `xai-grok-pager` compile without rewriting thousands of internal call sites, but their cloud/C/network implementations were stripped to local no-op stubs. **Do not pull upstream implementations back into these crates during sync:**

| Crate | Purpose of Stub | Key Files |
|---|---|---|
| `xai-grok-cloud-config` | Disables remote settings fetch & managed cloud policy | `src/lib.rs`, `src/managed_config/*`, `src/settings_*.rs` |
| `xai-grok-telemetry` / `xai-grok-otel` / `xai-tracing` | Disables OTEL, Sentry, Mixpanel, and trace uploads | `src/client.rs`, `src/sentry.rs`, `src/otel_layer.rs` |
| `xai-grok-login` | Disables `grok.com` OAuth2, OIDC, device-code flow, external auth refresh, and `XAI_API_KEY` — **KEEP `auth_provider.rs` and `token_output.rs` (`[auth_provider.<name>]`)** | `src/device_code.rs`, `src/flow.rs`, `src/oidc/*`, `src/external_auth.rs`, `src/refresh/*` |
| `xai-grok-mcp` | Disables MCP client/server runtime; adds zero-dep `rmcp_stub.rs` | `src/rmcp_stub.rs`, `src/servers.rs`, `src/oauth.rs` |
| `xai-grok-memory` | Disables remote/dream memory pipeline | `src/lib.rs`, `src/index.rs` |
| `xai-grok-session-search` | Removes `rusqlite` / SQLite FTS5 session search index | `src/lib.rs` |
| `xai-grok-update` | Disables self-update & version-policy blocking | `src/lib.rs` |
| `xai-grok-voice` | Disables voice dictation / audio capture | `src/lib.rs`, `src/pipeline.rs` |
| `xai-grok-announcements` | Disables remote announcements | `src/lib.rs` |
| `xai-grok-dashboard-store` | Disables multi-pane FleetView dashboard store | `src/lib.rs`, `src/store.rs` |
| `xai-grok-foreign-sessions` / `xai-grok-external-agent-migration` | Disables Claude/external agent session import | `src/lib.rs` |
| `xai-hunk-tracker` | Removes `gix`/`git2` diff tracking; no-op `HunkTrackerHandle` | `src/lib.rs`, `src/handle.rs`, `src/actor/*` |
| `xai-fast-worktree` | Disables git worktree pool & creation | `src/lib.rs` |
| `xai-codebase-graph` | Disables background code-nav graph indexing | `src/lib.rs` |
| `xai-grok-tools-api` | Pure-Rust replacement without protobuf/`tonic` | `src/lib.rs` |
| `xai-grok-workspace` | Pure-local workspace only: physically deleted `git2`, Prometheus (`src/prom_stub.rs`), entire remote Hub stack (`hub.rs`, `hub_server.rs`, `hub_channel.rs`, `hub_ids.rs`, `hub_auth/`, `host_kind.rs`, `permission/{hub_gate,hub_permission,sandbox_gate,sandbox_network}.rs`, daemon `sandbox/`, `WorkspaceOps::Proxy`) | `src/prom_stub.rs`, `src/session/git.rs`, `src/file_system/git_status.rs`, `src/workspace_ops.rs` |
| `xai-file-utils` | Removes GCS/S3 cloud storage clients | `src/gcs.rs`, `src/s3.rs`, `src/storage_client.rs` |
| `xai-grok-gboom` / `xai-grok-image` / `xai-system-power` / `xai-grok-extra-ca` | Hollowed / simplified local stubs | `src/lib.rs` |

---

## 4. Converged Runtime Modes & Core Patches (High-Conflict Sync Hotspots)

When merging upstream commits, always preserve these Prong invariants:

### 4.1 Single Display Mode (Minimal Scrollback-Native TUI)
- **No Fullscreen / Alt-Screen / Dashboard / Plan / ChatMode / Vim mode.**
- `crates/codegen/xai-grok-pager-minimal/src/welcome.rs`: Removed `set_viewport_area(y: 0)` and `terminal.clear()` so startup never clears the user's terminal; renders distinct 3-mode colored pronghorn logo (`prong` Sky→Teal→Emerald, `--grok` Amber→Orange→Coral, `--freehand` Violet→Indigo→Orchid).
- `crates/codegen/xai-grok-pager-minimal/src/live.rs`: Idle status hint renders a full-brightness mode-colored bold sparkle badge (`✦ prong · /help`, `✦ grok · /help`, `✦ freehand · /help`) with no divider rule and cleared `Modifier::DIM` base fill.
- **Thinking blocks hidden by default + live `Thinking…` status**:
  - `show_thinking_blocks` defaults to `false` across `cache.rs`, `resolve/ui.rs`, `settings/defs.rs`, and `settings/registry.rs` (opt-in via `/config` or `[ui] show_thinking_blocks = true`).
  - `crates/codegen/xai-grok-pager/src/acp/tracker.rs`: `hidden_thinking_active` keeps the live status row showing `Thinking…` during reasoning even when `show_thinking_blocks == false`.
  - `crates/codegen/xai-grok-pager/src/scrollback/state/mod.rs`: `finish_running_with_time()` keeps `max(local_ms, server_ms)` so server-buffered reasoning bursts report true duration instead of `Thought for 0.0s`.
- **Minimal `/recap` & `HarnessNote`**:
  - `crates/codegen/xai-grok-pager-minimal/src/commit.rs`: Holds `SessionEventBlock::is_loading_recap()` in live tail to prevent duplicate empty recap blocks.
  - `XaiSessionUpdate::HarnessNote` renders as muted `SystemMessageBlock` (flushing active streaming blocks first).
- **Streaming & scrollback performance optimizations (PR #59)**:
  - `crates/codegen/xai-grok-pager/src/scrollback/blocks/markdown_content.rs`: Frame-coalesced streaming Markdown/table layout (`render_dirty` flushed lazily on `ensure_wrapped()`/`ensure_rendered()`, cleared on `set_raw_mode()`).
  - `crates/codegen/xai-grok-pager/src/app/agent_view/mod.rs`: O(1) fast path in `sync_pending_user_input_marks()` via `had_pending_user_input_marks`.
  - `crates/codegen/xai-ratatui-inline/src/terminal.rs`: Dropped duplicate `ClearType::AfterCursor` when growing viewport height.
  - `crates/codegen/xai-grok-pager-minimal/src/full_view.rs`: Omitted redundant `;39`/`;49` default SGR resets in `cell_sgr()`.
- **Queue echo defense-in-depth & `BrokenPipe` handling (PR #61, #68)**:
  - `crates/codegen/xai-grok-pager/src/app/dispatch/prompt.rs`: `handle_prompt_response()` retires any lingering optimistic `shared_queue` echo for the finished `prompt_id` right after `finish_turn()`.
  - `crates/codegen/xai-grok-pager/src/{export_cmd,freehand_cmd}.rs`: Silently ignore `io::ErrorKind::BrokenPipe` on stdout writes (`prong export <id> | head`).
- **Physically deleted dead fullscreen folding actions & `ToggleMouseCapture`**: Removed `ActionId`/`Action` variants `Collapse`, `Expand`, `ToggleFold`, `ToggleExpandAll`, `ExpandAllThinking` (`h`/`l`/`e`/`E`/`Ctrl+E`), `ToggleMouseCapture` / `/toggle-mouse-reporting` / `resolve_mouse_reporting_toggle`, and `ScrollbackState::{collapse_all, expand_all, toggle_expand_all, expand_all_thinking, expand_all_groups}`, while keeping Minimal's shared `DisplayMode` renderer.
- **Zero-side-effect startup & `-r` picker**:
  - Idle start + exit (even hard `SIGKILL`) across all 3 modes creates zero session files/dirs and zero `active_sessions.{json,lock}`.
  - `--grok` sessions materialize lazily on disk only on the first real user prompt.
  - Bare `prong -r` opens the cwd-scoped interactive session picker directly without allocating a `session_id` or touching disk; delete uses `d` (NFS-safe tombstone rename, `Ctrl+D` removed) and `Esc` exits cleanly.
  - In-session `/resume`, `/new`, `/delete`, `Ctrl+N`, `Ctrl+R`, and dead Fullscreen `ToggleMouseCapture` / `/toggle-mouse-reporting` were physically deleted.
- `crates/codegen/xai-grok-pager/src/views/modal.rs`: Pruned deleted features from `/help` (`default_palette_entries`) and retained `/fork`, `/rewind`, `/rename`, `/session-info`, `/copy`, `/compact`, `/context`, `/history`, `/recap`, `/model`, `/effort`, `/multiline` (plus `--grok`-only `/hooks`, `/skills`, `/config-agents`); `/context-window` and `/goal` are available as slash commands.

### 4.2 Single Permission Mode (Auto-Review) & Security Fixes
- Locked to `PermissionMode::Auto` (fast-path rules + LLM safety classifier); `--allow` / `--deny` rules active in both default `prong` and `--grok`. Physically deleted `always-approve` / YOLO options, `/always-approve` (pager + shell `BuiltinAction::SetYolo`, PR #60), and shortcuts.
- **Third-party Claude Code & Cursor compatibility physically deleted** (PR #41): Removed `/etc/claude-code/managed-settings.json`, `~/.claude/settings*.json`, `.claude/settings*.json`, `CLAUDE.md`, `.claude/`, and `.cursor/` across permission policies, instructions, skills, rules, agents, and hooks. Preserved Prong native paths (`/etc/prong/`, `~/.prong/`, `.prong/`) and open-standard `AGENTS.md` / `.agents/`.
- **Literal `cd` target resolution in `protected_target()`** (PR #52):
  - `crates/codegen/xai-grok-permission-rules/src/shell_access.rs`: Added AST-based `ScriptCwdChange` / `script_cwd_change()` classifying static literal `cd` targets vs dynamic/unresolvable (`pushd`/`popd`, bare `cd`, `cd -`, `~`, `$VAR`, `CDPATH=` with relative `cd`).
  - `crates/codegen/xai-grok-workspace/src/permission/grants.rs`: Resolves relative write operands against initial `cwd` plus all chained/branched literal `cd` targets before calling `edit_target_protection()`, preventing benign `cd <workspace> && cat >> logs/worklog.md` from bypassing Auto-review while preserving hard prompts on sensitive or dynamic targets.
- **Subagent `task` fast-path, prompt details & classifier transcript isolation** (PR #65, #67):
  - `crates/codegen/xai-grok-workspace/src/permission/auto_mode/mod.rs`: `auto_mode_fast_path()` allows typed `AccessKind::Tool("task")` (matching `AccessKind::AgentMessage`: spoofed tool names on other access kinds stay gated; explicit `--deny` / `PreToolUse` hooks still run first; child subagent tool calls still go through the shared `PermissionHandle`).
  - `crates/codegen/xai-grok-pager/src/app/acp_handler/permissions.rs`: Added `task_args_lines()` so Ask-mode or hook-forced `task` modals show subagent type, background flag, description, and prompt preview instead of an empty modal.
  - `crates/codegen/xai-grok-shell/src/session/acp_session_impl/tool_calls.rs`: Skips `refresh_classifier_transcript()` when `self.startup_hints.is_subagent` so child subagents sharing the parent `PermissionHandle` never overwrite the root session's authentic first-party user turns.
- **Clearable user-named dev-host SSH & host-scoped `--allow` SSH rules** (PR #66):
  - `crates/codegen/xai-grok-workspace/templates/auto_mode_classifier_system_prompt.md`: Moves ordinary dev/build/container/GPU SSH commands to a host explicitly named in the user's live request (or previously approved for that host) from `Hard-wait` to `Clearable`; unnamed hosts and remote hard-wait actions (secret exfiltration, irreversible deletion, production mutation) remain `Hard-wait`.
  - `crates/codegen/xai-grok-permission-rules/src/policy.rs`: Added OpenSSH option parsing + `ssh_rule_is_host_scoped()` / `ssh_rule_authorizes_destination()`, allowing explicit host-pinned `--allow 'Bash(ssh *<host>*)'` rules to bypass the classifier only when the real SSH destination matches (rejecting broad `ssh*`/`ssh -o BatchMode=yes *`, remote-command substring smuggling, and local-exec options like `ProxyCommand`).
- **Classifier user-turn/summary caps for default `prong` (`--grok` untouched)** (PR #72):
  - `crates/codegen/xai-grok-workspace/src/permission/{auto_mode/mod.rs,mod.rs}`: Exported `CLASSIFIER_USER_TURN_MAX_LEN = 2_400` and `CLASSIFIER_SUMMARY_TURN_MAX_LEN = 4_000` alongside `CLASSIFIER_TURN_MAX_LEN = 400` for default `prong`'s `freehand/prong_tools.rs` (preserving CJK prompts and post-compaction `messages.json` user authorizations); `--grok`'s `laziness_classifier.rs` remains 100% aligned with upstream `grok-build`.

### 4.3 Single Inference Protocol (OpenAI Responses API), Aligned Retry & Multi-Model Discovery
- **Physically deleted all `ChatCompletions` & Anthropic `Messages` API dead code** (PR #64, -2,657 LOC): Deleted `xai-grok-sampling-types/src/messages.rs`, `conversation/{messages,chat_completions}.rs`, `xai-grok-sampler/src/stream/{chat_completions,messages}.rs`, `xai-grok-shell/src/bin/chat-history-downgrade.rs`, dead `client.rs` methods, `MessagesRequestWrapper`, and `ChatCompletion*` wire types; collapsed `ApiBackend` to sole `#[default] #[serde(alias = "chat_completions", alias = "messages")] Responses` (retained `impl From<ChatRequestMessage> for ConversationItem` in `conversation.rs` to keep reading legacy v0 `~/.grok/sessions/*.jsonl`).
- **Aligned HTTP/SSE automatic retry across all 3 modes** (PR #63):
  - `crates/common/xai-circuit-breaker/src/retry_policy.rs`: Added `408 Request Timeout` alongside `429` and `500..600` (minus `525`/`526`) in `RetryPolicy::edge_client()`.
  - `crates/codegen/xai-grok-sampler/src/{retry.rs,client.rs,actor/request_task.rs}`: Raised `RATE_LIMIT_RETRY_THRESHOLD` from `2` to `51` (default **50 retries** for HTTP `429`, no longer clamped by `DEFAULT_MAX_RETRIES = 15`), and added shared `extract_retry_after_from_body()` fallback when gateways omit the `Retry-After` HTTP header (e.g. `Retry after 34 s`, capped at `MAX_RETRY_AFTER_SECS = 120`).
  - `crates/common/xai-grok-compaction/src/code_compaction/failure.rs`: Added `"exceeds the context window"` matching in `is_context_length_error()` (PR #70) so OpenAI Responses API context-overflow rejections never waste retries and trigger `--grok` overflow recovery accurately.
- **All `XAI_API_KEY` code physically deleted**: Authentication uses only per-model `env_key`, dynamic `[auth_provider.<name>]`, or keyless custom `base_url`.
- **Keyless `GET /v1/models` auto-discovery**: `[endpoints] models_base_url` discovers available models with optional per-model overrides (`context_window`, `context_windows`, `reasoning_efforts`), also documented in `prong --setup`.
- **Runtime `/context-window` switching**: Supported across all 3 modes (`prong`, `--grok`, `--freehand`) with `-r` resume restoration.
- `crates/codegen/xai-grok-sampler/src/client.rs`: Automatic fallback from SSE streaming to non-streaming `POST /responses` when a server responds `400` with `"streaming is disabled"`.
- `crates/codegen/xai-grok-shell/src/agent/config.rs`: `ModelEntry::is_custom_endpoint()` enables keyless custom endpoints; `resolve_model_list()` never injects hardcoded SpaceXAI defaults when custom models are configured.
- `crates/codegen/xai-grok-shell/src/agent/auth_method.rs`: `build_auth_methods()` strictly advertises `xai.api_key` only (no stripped OAuth/OIDC flows).
- `crates/codegen/xai-grok-pager/src/app/mod.rs` & `headless.rs`: Pre-flight credential check runs **before** `init_terminal()`, printing a clean `FIRST_RUN_CONFIG_GUIDE`.

### 4.4 Pure-Local 17-Tool Set & Zero Compile-Time Git Dependencies
- `crates/codegen/xai-grok-agent/src/config.rs` & `builder.rs`: Only `grok-build` and `explore` presets retained (deleted `grok-computer`); removed cloud tools (`WebSearch`, `WebFetch`, `ImageGen`, `ImageEdit`, `VideoGen`, `SendFeedback`, `Lsp`, `Schedule`, `Memory`, `Mcp`).
- Removed `git2` / `libgit2-sys` / `gix` from all crates and root `Cargo.toml`; unified TLS on `rustls` + `ring` (removed `aws-lc-rs`).
- Deleted `hunk_tracker_mode` end-to-end across pager/shared/shell.

### 4.5 Minimal CLI Surface & Deleted Features
- **5 subcommands only**: `doctor`, `du`, `export`, `inspect`, `models` (+ top-level `--setup`, `--version`, `--help`). Deleted `agent`, `sessions`, `version`/`help` subcommands, and 6 hidden CLI flags.
- Deleted `OutputFormat::StreamingMessagesJson` (`--include-partial-messages`) and `xai-grok-pager/src/headless/reducer/messages/` (14 files); retained `plain` / `json` / `streaming-json`.
- Deleted `/tutorial`, `show_tips`, entire `xai-grok-pager/src/tips/` directory (11 files), 14 dead `[ui]` fields, and dead/Fullscreen-only or redundant slash commands (`always-approve`, `resume`, `new`, `delete`, `export` — CLI `prong export <id>` remains — `find`, `timeline`, `theme`, `compact_mode`, `timestamps`, `home`, `announcements`, `dashboard`, `docs`, `feedback`, `gboom`, `login`, `loop_cmd`, `memory`, `plan`, `remember`, `usage`, `view_plan`, `voice`, `workflows`).
- Cleaned `xai-grok-shell/src/inspect/mod.rs` (removed Plugins/Marketplaces/MCP/LSP sections) and `disk_usage_cmd/` (removed `--clean`, `--clean-orphaned`, Worktrees block).

---

## 5. Branding, Paths, Assets & Version Divergence

Internal `xai-grok-*` crate names are intentionally kept unchanged to minimize upstream merge conflicts. User-facing surfaces were renamed cleanly:

| Surface | Upstream `grok-build` | Prong (`main`) | Key Files |
|---|---|---|---|
| Binary name | `grok` | `prong` | `xai-grok-pager-bin/Cargo.toml`, `main.rs`, `app/cli.rs` |
| Config home & env | `~/.grok/`, `$GROK_HOME` | `~/.prong/`, `$PRONG_HOME` | `xai-dirs/src/lib.rs`, `xai-grok-pager-render/src/util.rs`, `xai-grok-workspace/src/workspace_ops.rs` |
| Project config dirs | `.grok/` (+ `.claude`/`.cursor`) | `.prong/` + open-standard `AGENTS.md` / `.agents/` only | `xai-grok-config/src/compat.rs`, `xai-grok-permission-rules/src/project_config.rs`, `xai-grok-agent/src/discovery.rs`, `xai-grok-hooks/src/{discovery,trust}.rs`, `xai-grok-shell/src/{extensions/skills.rs,config/watcher.rs}` |
| System config dir | `/etc/grok/` | `/etc/prong/` | `xai-grok-config/src/paths.rs` |
| Default `prong` session dir | *(none)* | `$PRONG_HOME/sessions/` (default `~/.prong/sessions/`) | `xai-grok-shell/src/freehand/mod.rs` |
| `--grok` session dir | `~/.grok/sessions/` | `$GROK_HOME/sessions/` (default `~/.grok/sessions/`, or `$PRONG_HOME/grok/sessions/` when only `PRONG_HOME` set) | `xai-grok-shell/src/freehand/mod.rs` (`grok_session_home`), `session/{persistence.rs,fork.rs,usage_file.rs,storage/jsonl/mod.rs,storage/search.rs}`, `extensions/{repair.rs,prompt_history.rs,suggest/history_provider.rs}` |
| Terminal logo & title | Grok ring (`logo05.txt`/`logo07.txt`), title `grok` | 3-mode colored Pronghorn Antelope braille art + `assets/icon.svg`, title `prong` | `xai-grok-pager/assets/logo/logo0{5,7}.txt`, `xai-grok-pager-minimal/src/welcome.rs`, `notifications/title.rs`, `app/mod.rs` |
| Package version | `1.0.45` | `0.1.9` | `Cargo.toml` in `xai-grok-version`, `xai-grok-shell`, `xai-grok-pager`, `xai-grok-pager-bin` |
| Attribution | `LICENSE` only | `LICENSE` + `THIRD_PARTY_NOTICES.md` | repo root |

---

## 6. Default `prong` & `--freehand` Integration Seams in Upstream Grok Files

Default `prong` and `--freehand` live almost entirely in self-contained `crates/codegen/xai-grok-shell/src/freehand/` + `crates/codegen/xai-grok-pager/src/freehand_cmd.rs`. Only these small hooks touch upstream files:

1. `crates/codegen/xai-grok-shell/src/lib.rs`: `pub mod freehand;`
2. `crates/codegen/xai-grok-shell/src/agent/config.rs`: `SessionConfig.mode: Option<SessionMode>` (defaults to `SessionMode::Prong`)
3. `crates/codegen/xai-grok-shell/src/agent/mvp_agent/{mod.rs,agent_ops.rs,acp_agent.rs}`: `freehand_host: FreehandSessionHost`, `is_freehand_mode()` (covers `Prong` and `Freehand`), early-return dispatches in `acp::Agent` methods, and `cancel_all()` in `flush_all_sessions()`
4. `crates/codegen/xai-grok-pager/src/app/{cli.rs,mod.rs,session_startup.rs}`: bare `prong` default mode + `--grok` / `--freehand` switches, `-c` / `-r` session resolution & picker, exit resume hint
5. `crates/codegen/xai-grok-pager/src/minimal/api.rs`: `active_session_mode_label()` / `is_freehand_session_mode()`
6. `crates/codegen/xai-grok-pager-bin/src/main.rs`: `set_cli_session_mode(...)` and `Command::Export` dispatch

---

## 7. Upstream Sync Playbook (`xai-org/grok-build`)

1. **Fetch & inspect upstream changes since baseline:**
   ```sh
   git fetch origin main
   git log --oneline 2bdd1d6a6369..origin/main --stat
   ```
2. **Safe-to-cherry-pick subsystems** (minimal divergence from upstream):
   - `crates/codegen/xai-grok-hooks/` (preserve `.prong` path and no Claude/Cursor discovery)
   - `crates/codegen/xai-grok-permission-rules/` (preserve `.prong`, no Claude/Cursor policy, zero `git2`, `script_cwd_change()`, and `ssh_rule_authorizes_destination()`)
   - `crates/common/xai-grok-compaction/` (preserve `"exceeds the context window"` in `code_compaction/failure.rs`)
   - `crates/codegen/xai-grok-subagent-resolution/`
   - `crates/codegen/xai-grok-tools/src/implementations/` (local file/grep/bash/todo/monitor tools)
   - `crates/codegen/xai-grok-pager-minimal/` & `crates/codegen/xai-grok-pager-render/` (preserve no-clear 3-mode welcome, bright `✦ <mode> · /help` idle badge, `/recap` live-tail dedup, `-r` picker `d` delete footer)
   - `crates/codegen/xai-grok-shell/src/session/storage/jsonl/` (preserve `grok_session_home()` and lazy materialization)
3. **Never blindly merge** (always review line-by-line):
   - Root `Cargo.toml` / `Cargo.lock` (do not re-introduce deleted crates, `xai-grok-active-sessions`, `git2`/`gix`, `rusqlite`, `tonic`/`prost`, `aws-lc-rs`, or `axum`)
   - `xai-grok-workspace/src/permission/{grants.rs,auto_mode/mod.rs}` and `xai-grok-workspace/templates/auto_mode_classifier_system_prompt.md` (preserve literal `cd` resolution in `protected_target()`, typed `task` fast-path allow, and clearable user-named dev-host SSH)
   - `xai-grok-shell/src/agent/{auth_method.rs,config.rs,mvp_agent/acp_agent.rs}` (preserve no `XAI_API_KEY`, keyless `[endpoints] models_base_url`, and `SessionMode::Prong` default)
   - `xai-grok-sampler/src/{client.rs,retry.rs}` (preserve Responses-only surface, non-streaming fallback, `RATE_LIMIT_RETRY_THRESHOLD = 51`, and `extract_retry_after_from_body()`)
   - `xai-grok-pager/src/app/{cli.rs,mod.rs,session_startup.rs}` and `xai-grok-pager-bin/src/main.rs`
4. **Post-sync verification checklist:**
   - `cargo tree -p xai-grok-pager-bin` confirms 0 `git2`/`gix`/`rusqlite`/`tonic`/`prost`/`aws-lc-rs` crates
   - `cargo test --locked -p xai-grok-shell --test freehand_tests --test protected_target_cd_tests` (all 46 + 1 tests pass)
   - Static musl release build via `rust:1.94-slim` + `musl-tools` + `lld` (`target-feature=+crt-static`) verified with `file` (`static-pie linked`)
   - Smoke test all 3 modes (`prong`, `--grok`, `--freehand`): idle zero-side-effect exit, unconfigured first-run guide, keyless custom model, `-c`/`-r` picker & resume, `/context-window`.
