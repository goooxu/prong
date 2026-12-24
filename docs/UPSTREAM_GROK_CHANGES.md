# Upstream Sync Guide: Changes Relative to `xai-org/grok-build`

This document tracks every structural, behavioral, and file-level divergence between **Prong** (`prong`) and upstream [`xai-org/grok-build`](https://github.com/xai-org/grok-build), so future upstream updates can be cherry-picked or rebased systematically.

---

## 1. Upstream Baseline

- **Upstream repository:** `https://github.com/xai-org/grok-build` (`origin`)
- **Base commit:** `2bdd1d6a6369` (`Synced from monorepo`)
- **Prong branch snapshot:** `main` @ `384f702` (PRs #1–#9 and #11 merged)
- **Overall delta (`origin/main..main`):** ~1,710 files changed, +16.9k / -631.7k lines; workspace crates reduced from 103 → 87; `xai-grok-pager-bin` dependency graph reduced from >1,450+ to ~498 crates (zero `protoc`, zero C Git/SQLite/GUI/OTEL libraries).

---

## 2. Physically Deleted Workspace Crates (16 members removed from `Cargo.toml`)

All removed from root `Cargo.toml` and deleted from disk; drop any upstream changes touching these paths during sync:

- `crates/build/xai-proto-build` (eliminated `protoc` / `tonic` / `prost` build requirement)
- `crates/codegen/ptyctl`, `crates/codegen/ptyctl-cli`
- `crates/codegen/xai-gix-status`
- `crates/codegen/xai-grok-diag-server`
- `crates/codegen/xai-grok-lifecycle`
- `crates/codegen/xai-grok-mermaid`
- `crates/codegen/xai-grok-pager-pty-harness`
- `crates/codegen/xai-grok-plugin-marketplace`
- `crates/codegen/xai-grok-secrets`
- `crates/codegen/xai-grok-test-support`
- `crates/codegen/xai-grok-workspace-daemon`
- `crates/codegen/xai-mixpanel`
- `crates/codegen/xai-sqlite-journal`
- `crates/codegen/xai-workflow`
- `crates/common/xai-computer-hub-mcp-adapter`

*(Several additional auxiliary crates/tests were removed or emptied in PR #1; always resolve upstream deletions in favor of Prong's trimmed workspace.)*

---

## 3. Hollowed / No-Op Stub Crates (Retained Only for Type Signatures)

These crates remain in the workspace so `xai-grok-shell` and `xai-grok-pager` compile without rewriting thousands of internal call sites, but their cloud/C/network implementations were stripped to local no-op stubs. **Do not pull upstream implementations back into these crates during sync:**

| Crate | Purpose of Stub | Key Files |
|---|---|---|
| `xai-grok-cloud-config` | Disables remote settings fetch & managed cloud policy | `src/lib.rs`, `src/managed_config/*`, `src/settings_*.rs` |
| `xai-grok-telemetry` / `xai-grok-otel` / `xai-tracing` | Disables OTEL, Sentry, Mixpanel, and trace uploads | `src/client.rs`, `src/sentry.rs`, `src/otel_layer.rs` |
| `xai-grok-login` | Disables `grok.com` OAuth2, OIDC, device-code flow, and external auth refresh — **KEEP `auth_provider.rs`, `token_output.rs`, and `auth_method.rs` (`XAI_API_KEY` + `[auth_provider.<name>]`)** | `src/device_code.rs`, `src/flow.rs`, `src/oidc/*`, `src/external_auth.rs`, `src/refresh/*` |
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
| `xai-grok-egress-proxy` | Disables network egress proxy | `src/lib.rs` |
| `xai-grok-tools-api` | Pure-Rust replacement without protobuf/`tonic` | `src/lib.rs` |
| `xai-grok-workspace` | Removes `git2`, Prometheus (`src/prom_stub.rs`), hub server, remote uploads | `src/prom_stub.rs`, `src/session/git.rs`, `src/file_system/git_status.rs` |
| `xai-file-utils` | Removes GCS/S3 cloud storage clients | `src/gcs.rs`, `src/s3.rs`, `src/storage_client.rs` |
| `xai-computer-hub-sdk` | Hollowed hub/donation transport | `src/*.rs` |
| `xai-grok-gboom` / `xai-grok-image` / `xai-system-power` / `xai-grok-extra-ca` | Hollowed / simplified local stubs | `src/lib.rs` |

---

## 4. Converged Runtime Modes & Core Patches (High-Conflict Sync Hotspots)

When merging upstream commits, always preserve these Prong invariants:

### 4.1 Single Display Mode (Minimal Scrollback-Native TUI)
- **No Fullscreen / Alt-Screen / Dashboard / Plan / ChatMode / Vim mode.**
- `crates/codegen/xai-grok-pager-minimal/src/welcome.rs`: Removed `set_viewport_area(y: 0)` and `terminal.clear()` so startup never clears the user's terminal.
- `crates/codegen/xai-grok-pager-minimal/src/live.rs`: Idle status hint shows active session mode (`grok · /help` / `freehand · /help`) rather than `minimal · /help`.
- `crates/codegen/xai-grok-pager-minimal/src/panel.rs` & `xai-grok-pager/src/app/modals.rs`: `/resume` picker renders `d/ctrl+d delete` footer + `y confirm · n cancel` prompt and binds `Ctrl+D` to arm deletion.
- `crates/codegen/xai-grok-pager/src/views/modal.rs`: Pruned 14 deleted features from `/help` (`default_palette_entries`) and added `/fork`, `/rewind`, `/effort`, `/export`, `/copy`, `/history`, `/recap`.

### 4.2 Single Permission Mode (Auto-Review)
- Locked to `PermissionMode::Auto` (fast-path rules + LLM safety classifier); `--allow` / `--deny` rules still active in `--grok` mode.

### 4.3 Single Inference Protocol (OpenAI Responses API) + Keyless & Non-Streaming Support
- `crates/codegen/xai-grok-sampling-types/src/types.rs` & `crates/codegen/xai-grok-sampler/src/actor/request_task.rs`: Locked to `ApiBackend::Responses` (`/v1/responses`).
- `crates/codegen/xai-grok-sampler/src/client.rs`: Added automatic fallback from SSE streaming to non-streaming `POST /responses` when a server responds `400` with `"streaming is disabled"`.
- `crates/codegen/xai-grok-shell/src/agent/config.rs`:
  - Added `ModelEntry::is_custom_endpoint()` so any `[model.<name>]` whose `base_url` is outside `api.x.ai` / `grok.com` works keyless.
  - `resolve_model_list()` skips embedded SpaceXAI `default_models.json` entries (`Grok 4.6` / `Grok 4.5`) whenever `[model.*]` entries are configured and `XAI_API_KEY` is unset.
- `crates/codegen/xai-grok-shell/src/agent/auth_method.rs`: `build_auth_methods()` strictly advertises `xai.api_key` only (never advertises stripped `grok.com` / `oidc` / `cached_token` OAuth flows).
- `crates/codegen/xai-grok-shell/src/cli_models.rs` & `xai-grok-pager/src/models.rs`: Added `AuthStatus::CustomEndpoint` so `prong models` does not falsely print `You are not authenticated.` for keyless endpoints.
- `crates/codegen/xai-grok-pager/src/app/mod.rs` & `headless.rs`: Pre-flight credential check runs **before** `init_terminal()`, printing a clean 4-option `FIRST_RUN_CONFIG_GUIDE` with zero blank lines and no `Error:` prefix.

### 4.4 Pure-Local 17-Tool Set & Zero Compile-Time Git Dependencies
- `crates/codegen/xai-grok-agent/src/config.rs` & `builder.rs`: Only `grok-build` and `explore` presets retained (deleted `grok-computer`); removed cloud tools (`WebSearch`, `WebFetch`, `ImageGen`, `ImageEdit`, `VideoGen`, `SendFeedback`, `Lsp`, `Schedule`, `Memory`, `Mcp`).
- Removed `git2` / `libgit2-sys` / `gix` from all crates and root `Cargo.toml`; unified TLS on `rustls` + `ring` (removed `aws-lc-rs`).
- Deleted `hunk_tracker_mode` end-to-end across pager/shared/shell.

### 4.5 Deleted CLI Subcommands, Flags, Slash Commands, Settings & Output Formats
- Deleted `OutputFormat::StreamingMessagesJson` (`--include-partial-messages`) and `xai-grok-pager/src/headless/reducer/messages/` (14 files); retained `plain` / `json` / `streaming-json`.
- Deleted `/tutorial`, `show_tips`, and entire `xai-grok-pager/src/tips/` directory (11 files).
- Deleted 20 dead / Fullscreen-only slash commands (`find`, `timeline`, `theme`, `compact_mode`, `timestamps`, `home`, `announcements`, `dashboard`, `docs`, `feedback`, `gboom`, `login`, `loop_cmd`, `memory`, `plan`, `remember`, `usage`, `view_plan`, `voice`, `workflows`).
- Reduced `xai-grok-pager/src/settings/defs.rs` to 11 Minimal-effective settings.
- Cleaned `xai-grok-shell/src/inspect/mod.rs` (removed Plugins/Marketplaces/MCP/LSP sections) and `disk_usage_cmd/` (removed `--clean`, `--clean-orphaned`, Worktrees block).
- Physically deleted standalone `prong agent` (ACP stdio backend, `-1,590 LOC`: `agent_command.rs`, `agent_runtime.rs`, `Command::Agent`, `StdioReplayState`) and redundant `prong sessions` CLI subcommand (`-245 LOC`: `sessions_cmd.rs`, `Command::Sessions`; superseded by TUI `/resume`).

---

## 5. Branding, Paths, Assets & Version Divergence

Internal `xai-grok-*` crate names are intentionally kept unchanged to minimize upstream merge conflicts. User-facing surfaces were renamed cleanly:

| Surface | Upstream `grok-build` | Prong (`main`) | Key Files |
|---|---|---|---|
| Binary name | `grok` | `prong` | `xai-grok-pager-bin/Cargo.toml`, `main.rs`, `app/cli.rs` |
| Config home & env | `~/.grok/`, `$GROK_HOME` | `~/.prong/`, `$PRONG_HOME` | `xai-dirs/src/lib.rs`, `xai-grok-pager-render/src/util.rs`, `xai-grok-workspace/src/workspace_ops.rs` |
| Project config dirs | `.grok/` | `.prong/` | `xai-grok-config/src/compat.rs`, `xai-grok-permission-rules/src/project_config.rs`, `xai-grok-agent/src/discovery.rs`, `xai-grok-hooks/src/{discovery,trust}.rs`, `xai-grok-shell/src/{extensions/skills.rs,config/watcher.rs}` |
| System config dir | `/etc/grok/` | `/etc/prong/` | `xai-grok-config/src/paths.rs` |
| `--grok` session dir | `~/.grok/sessions/` | `$GROK_HOME/sessions/` (default `~/.grok/sessions/`, or `$PRONG_HOME/grok/sessions/` when only `PRONG_HOME` set) | `xai-grok-shell/src/freehand/mod.rs` (`grok_session_home`), `session/{persistence.rs,fork.rs,usage_file.rs,storage/jsonl/mod.rs,storage/search.rs}`, `extensions/{repair.rs,prompt_history.rs,suggest/history_provider.rs}` |
| Terminal logo & title | Grok ring (`logo05.txt`/`logo07.txt`), title `grok` | Pronghorn Antelope braille art + `assets/icon.svg`, title `prong` | `xai-grok-pager/assets/logo/logo0{5,7}.txt`, `notifications/title.rs`, `app/mod.rs` |
| Package version | `1.0.45` | `0.1.6` | `Cargo.toml` in `xai-grok-version`, `xai-grok-shell`, `xai-grok-pager`, `xai-grok-pager-bin` |
| Attribution | `LICENSE` only | `LICENSE` + `THIRD_PARTY_NOTICES.md` | repo root |

---

## 6. FreeHand Integration Seams in Upstream Grok Files

FreeHand lives almost entirely in self-contained `crates/codegen/xai-grok-shell/src/freehand/` + `crates/codegen/xai-grok-pager/src/freehand_cmd.rs`. Only these small hooks touch upstream files:

1. `crates/codegen/xai-grok-shell/src/lib.rs`: `pub mod freehand;`
2. `crates/codegen/xai-grok-shell/src/agent/config.rs`: `SessionConfig.mode: Option<SessionMode>`
3. `crates/codegen/xai-grok-shell/src/agent/mvp_agent/{mod.rs,agent_ops.rs,acp_agent.rs}`: `freehand_host: FreehandSessionHost`, `is_freehand_mode()`, early-return dispatches in 10 `acp::Agent` methods, and `cancel_all()` in `flush_all_sessions()`
4. `crates/codegen/xai-grok-pager/src/app/{cli.rs,mod.rs,session_startup.rs}`: `--grok` / `--freehand` / `--session-mode` (mutually exclusive), explicit-mode enforcement, `-c` / `-r` FreeHand session resolution, exit resume hint
5. `crates/codegen/xai-grok-pager/src/minimal/api.rs`: `is_freehand_session_mode()`
6. `crates/codegen/xai-grok-pager-bin/src/main.rs`: `set_cli_session_mode(...)` and `Command::Export` dispatch

---

## 7. Upstream Sync Playbook (`xai-org/grok-build`)

1. **Fetch & inspect upstream changes since baseline:**
   ```sh
   git fetch origin main
   git log --oneline 2bdd1d6a6369..origin/main --stat
   ```
2. **Safe-to-cherry-pick subsystems** (minimal divergence from upstream):
   - `crates/codegen/xai-grok-hooks/` (preserve `.prong` path in `discovery.rs`/`trust.rs`)
   - `crates/codegen/xai-grok-permission-rules/` (preserve `.prong` in `project_config.rs` and zero `git2`)
   - `crates/codegen/xai-grok-compaction/` & `crates/common/xai-grok-compaction/`
   - `crates/codegen/xai-grok-subagent-resolution/`
   - `crates/codegen/xai-grok-tools/src/implementations/` (local file/grep/bash/todo/monitor tools)
   - `crates/codegen/xai-grok-pager-minimal/` & `xai-grok-pager-render/` (preserve no-clear welcome, status hint, `/resume` delete footer)
   - `crates/codegen/xai-grok-shell/src/session/storage/jsonl/` (preserve `grok_session_home()`)
3. **Never blindly merge** (always review line-by-line):
   - Root `Cargo.toml` / `Cargo.lock` (do not re-introduce deleted crates, `git2`/`gix`, `rusqlite`, `tonic`/`prost`, `aws-lc-rs`, or `axum`)
   - `xai-grok-shell/src/agent/{auth_method.rs,config.rs,mvp_agent/acp_agent.rs}`
   - `xai-grok-sampler/src/client.rs` (preserve Responses API non-streaming fallback)
   - `xai-grok-pager/src/app/{cli.rs,mod.rs,session_startup.rs}` and `xai-grok-pager-bin/src/main.rs`
4. **Post-sync verification checklist:**
   - `cargo tree -p xai-grok-pager-bin` confirms 0 `git2`/`gix`/`rusqlite`/`tonic`/`prost`/`aws-lc-rs` crates
   - `cargo test -p xai-grok-shell --test freehand_tests` (all tests pass)
   - Static musl release build via `rust:1.94-slim` + `musl-tools` + `lld` (`target-feature=+crt-static`) verified with `file` (`static-pie linked`)
   - Smoke test both `--grok` and `--freehand` modes (unconfigured first-run guide, custom model without `Grok 4.x`, `-c`/`-r` resume).
