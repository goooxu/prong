# Upstream Sync Guide: Changes Relative to `microsoft/FreeHand`

This document maps Prong's `--freehand` session mode and default `prong` session mode (`crates/codegen/xai-grok-shell/src/freehand/`) back to upstream [`microsoft/FreeHand`](https://github.com/microsoft/FreeHand) and records every intentional divergence so future upstream improvements can be ported cleanly.

---

## 1. Upstream Baseline

- **Upstream repository:** `https://github.com/microsoft/FreeHand`
- **Initial migration baseline:** `3a712af82a5a` (`2026-12-18`, `main`)
- **Latest audited upstream commit:** `d1b0e38f9e0e` (`2026-12-24`, `main`; ported applicable fixes `#676`, `#677` in PR #54)
- **Prong branch snapshot:** `main` (`v0.1.9`, PRs #1–#72 merged)
- **Upstream license:** MIT License (`Copyright (c) Microsoft Corporation`) — reproduced in [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md)
- **Implementation language:** Upstream is Python (`src/freehand/`); Prong's port is 100% pure Rust inside `xai-grok-shell::freehand` with zero new Cargo dependencies.

---

## 2. Source-to-Rust File Mapping

| Upstream `microsoft/FreeHand` File | Prong Rust Module | Ported Responsibilities |
|---|---|---|
| `src/freehand/runtime/auth.py` (`home()`) | `crates/codegen/xai-grok-shell/src/freehand/mod.rs` | `$FREEHAND_HOME` / `$PRONG_HOME` resolution (`0700` on writes only), `SessionMode` (`Prong` / `Grok` / `Freehand`), endpoint & `[auth_provider.*]` credential resolution with whitespace trimming & sanitized non-leaking token validation (`validate_bearer_token`, upstream `#677`) |
| `src/freehand/prompt.md` + `src/freehand/session.py` | `crates/codegen/xai-grok-shell/src/freehand/store.rs` | Flat session store (`YYYYMMDD-HHMMSS-6hex` or UUIDv7), `session.json`, `config.json`, `prompt.md` (`FREEHAND_PROMPT_TEMPLATE` + `PRONG_PROMPT_TEMPLATE`), `transcript.json`, `messages.json`, `.state/meta.json` (`read_meta_checked`), `.state/session.lock` (`fs2`), `log/journal.jsonl` (`read_journal_events`, `filter_journal_after_rewinds`), `asked`-timestamp sorting, prefix/title lookup, `fork`, upstream-aligned journal-backed `export_markdown_for_mode` / `export_markdown`, path-traversal validation |
| `src/freehand/snapshots.py` | `crates/codegen/xai-grok-shell/src/freehand/snapshots.rs` | External `git` CLI private snapshot repo (`$FREEHAND_HOME/snapshots/<folder>-<sha16>/` or `$PRONG_HOME/snapshots/...`), `workdir`, `freehand.lock`, `objects/info/alternates` borrowing, `>1 MiB`, build-dir, and nested `.git` repository exclusion (PR #47), pre-turn `checkpoint`, post-turn `finish`, bare-array `snapshots.json`, commit-anchored `/rewind` (`All` / `ConversationOnly` / `FilesOnly`), 200-path `:(literal)` checkout batching |
| `src/freehand/runtime/agent.py` | `crates/codegen/xai-grok-shell/src/freehand/runtime.rs` | Unbounded main-session Bitter-Lesson loop (PR #45; optional `max_rounds` cap with `StopReason::MaxTurnRequests`), `bash`-only tool in `--freehand` (always saving full `$ <cmd>\n` output to `log/outputs/t<NNN>_c<k>.txt`) or 17-tool `ProngToolkit` in default `prong`, lossless append-only `log/journal.jsonl` (`model_call`, `reasoning`, full `tool_call.args`, `tool_result.output`/`result`, `transcript_revert`, `compaction`, PR #56/#71), `recover_last_turn` recovery from `log/outputs/` & `journal.jsonl` when `.state/meta.json` is missing/corrupt (upstream `#676`), SHA-256 `transcript.json` self-edit detection (between turns & mid-turn preserving tail), `.state/transcript.last_good.json` rollback with `merge_rollback_items` (never promoted on failed turns, PR #70), compact `k`/`M` `[harness]` meter (PR #44; omits `elapsed` in default `prong` while preserving it in `--freehand`, PR #50), guaranteed `status = "idle"` reset & concise SSE/HTTP `code: message` error extraction (PR #70), edge-of-window (`context_window - 16,384`) & server-overflow automatic rolling compaction + retry (PR #71), OpenAI Responses API SSE with reasoning deltas + `prompt_cache_key` + HTTP/2 keepalive/`tcp_nodelay` (PR #37) + non-streaming fallback + HTTP 401 `auth_provider` re-mint + `--grok`-aligned automatic HTTP/SSE retry (`429` default 50 retries with `Retry-After` header/body parsing, `408`/`5xx`/transport/empty-SSE retry with `[harness]` countdown & instant `Ctrl+C` cancel, PR #63) + `call_responses_classifier_query` SSE side-query with `ClassifierQueryHints` caching (PR #46) + child-subagent `ChildMessageInbox` active message draining (PR #67) |
| *(Prong-native extension)* | `crates/codegen/xai-grok-shell/src/freehand/prong_tools.rs` | Default `SessionMode::Prong` upgrade layer: all 17 pure-local Grok tools (omitting `ask_user_question` on child subagents to match `--grok`, PR #67), descriptive `format_tool_title()` (PR #65), `AGENTS.md` / `.prong/rules/*.md` discovery (`discover_prong_agents_md`, PR #42), full Grok `PermissionManager` security review (`--allow`/`--deny`, `GatePreflight`, Auto-review LLM classifier with `project_prong_classifier_turns_with_history` retaining 2,400-byte user turns, 4,000-byte stripped compaction summaries, bounded `messages.json` post-compaction restoration [first 2 + recent 6, ≤12 KB], bounded 32-tool window, child subagent no-op guard preserving parent user turns, and `journal.jsonl` permission audit fields, PR #51/#67/#72), live subagent cards, live `send_subagent_message` + completed-subagent in-place wake (`supports_wake = true`) & persisted `<session_dir>/subagents/<id>/` for `task(resume_from=...)` via `for_coordinator_session` + `ChildMessageInbox` (PR #67/#75), deduplicated async auto-wake (`ReportedTaskCompletions`, PR #58), native `/recap` & `/goal` |
| `src/freehand/runtime/compaction.py` *(pure-Rust port)* | `crates/codegen/xai-grok-shell/src/freehand/compaction.rs` | FreeHand-aligned rolling compaction (original pure Rust, decoupled from `xai-grok-compaction`, zero `pi-mono` code): `<summary>` envelope (plus legacy Prong upgrade), tool-pair/assistant-group/split-turn cut selection, `reasoning`/`[harness]` filtering & 2,000-char tool output truncation, 50%-budget rolling chunking for oversized histories, pre-compaction archiving to `log/outputs/compaction-*.json`, concurrent edit protection, manual `/compact` + edge-of-window (`context_window - 16,384`) & server-overflow automatic fallback (PR #71) |
| `src/freehand/ui.py` / `tui.py` / `cli.py` | `crates/codegen/xai-grok-shell/src/freehand/acp_bridge.rs` + `crates/codegen/xai-grok-pager/src/freehand_cmd.rs` | Bridges `FreehandAgent` directly into Prong's `MvpAgent` ACP trait so Minimal TUI and headless `-p` are 100% shared; immediate `promptId` ACK (`UserMessageChunk`, PR #39), `x.ai/queue/changed` broadcasts & `PromptResponse._meta.promptId` correlation (PR #68), `XaiSessionUpdate::HarnessNote` separation (PR #37), runtime `/context-window` switching & `-r` restore (PR #35); `freehand_cmd.rs` handles CLI `export` (ignoring `BrokenPipe`, PR #61) |
| `tests/test_*.py` | `crates/codegen/xai-grok-shell/tests/freehand_tests.rs` + `protected_target_cd_tests.rs` | 47 integration tests in `freehand_tests.rs` (bidirectional upstream `~/.freehand/` fixture compatibility, parallel tool-call & split-turn rolling compaction + server-overflow recovery, concise SSE/HTTP error formatting & idle meta status reset, SSE reasoning/headers, 429/408/empty-SSE retry & cancellation, host-scoped SSH & typed `task` permission policies, live `send_subagent_message`, completed-subagent wake, `task(resume_from=...)`, & subagent `ask_user_question` isolation, classifier fallback & post-compaction CJK/user-auth transcript projection, compact meter, unbounded rounds, nested git repo snapshots, bearer validation, corrupt-meta turn recovery, lossless journal & rewind-aware export including `FilesOnly` preservation) + end-to-end `protected_target_cd_tests.rs` |

---

## 3. On-Disk Compatibility Contract (`--freehand` Preserved 1:1 with Upstream)

Sessions created by Prong `--freehand` can be opened by upstream `freehand` and vice versa (default `prong` mode uses the identical flat layout under `$PRONG_HOME/sessions/` & `$PRONG_HOME/snapshots/`):

```text
$FREEHAND_HOME/                       # default ~/.freehand (0700 on writes; $PRONG_HOME/freehand if only PRONG_HOME is set)
├── sessions/
│   └── <YYYYMMDD-HHMMSS-6hex>/       # (or TUI optimistic UUIDv7; upstream scans any subdir with session.json)
│       ├── session.json              # { id, cwd, project, created (+0000), interactive, title, ..extra }
│       ├── config.json               # { provider: "openai-responses", model, api_base, workdir, auth, api_key_env, ..extra }
│       ├── prompt.md                 # Rendered ~200-word prompt (--freehand) or ~280-word prompt (default prong)
│       ├── transcript.json           # {"items": [...]} (reader also accepts bare [...])
│       ├── messages.json             # [{ time, items, commit, text, ..extra }]
│       ├── snapshots.json            # Bare JSON array: [{ commit, end, label, time, owner, ..extra }]
│       ├── log/
│       │   ├── journal.jsonl         # Append-only { ts, turn, kind, ... } (+ optional permission audit fields in prong mode)
│       │   └── outputs/              # Persisted full bash outputs (`t<NNN>_c<k>.txt`) in `--freehand`
│       └── .state/
│           ├── meta.json             # Upstream-aligned counters/hashes + reasoning_tokens/cached_tokens + #[serde(flatten)] extra
│           ├── transcript.last_good.json
│           └── session.lock          # Exclusive fs2 flock held during turns & delete
└── snapshots/
    └── <dir_name>-<sha256_16>/       # Private bare git store (workdir, freehand.lock, objects/info/alternates)
```

All JSON structs (`SessionManifest`, `FreehandEndpointConfig`, `SessionMeta`, `UserMessageRecord`, `SnapshotEntry`) use `#[serde(flatten)] extra: BTreeMap<String, Value>` so upstream-only fields (e.g. `worktree`, `progress_updates`) survive round-trips losslessly.

---

## 4. Intentional Divergences from Upstream `microsoft/FreeHand`

Keep these intentional differences when porting future upstream commits:

| Area | Upstream `microsoft/FreeHand` | Prong `--freehand` (& Default `prong`) | Reason |
|---|---|---|---|
| **UI & Daemon** | Python TUI (`prompt_toolkit`), Web UI, Electron Desktop, background HTTP `daemon.py` (`web.json`) | Shared Rust Minimal TUI (`xai-grok-pager`) + headless (`-p`) via `MvpAgent` ACP bridge; **no HTTP daemon or web server** | Single static Rust binary, zero server/daemon surface |
| **Configuration & Credentials** | `$FREEHAND_HOME/config.json`, `auth.json` (ChatGPT/Google OAuth), multi-provider (`anthropic`, `openai-chat`, `copilot`, LiteLLM gateway) | Unified `~/.prong/config.toml` (`[models]`, `[model.*]`, `[auth_provider.*]`, `[endpoints] models_base_url`), **OpenAI Responses API only** (keyless custom endpoints + `[auth_provider.*]` with 401 re-mint) + runtime `/context-window` | Single protocol, unified config across `prong`, `--grok`, and `--freehand` |
| **Default `prong` Mode Layer** | Single `bash`-only mode | Default `prong` (`SessionMode::Prong`) layers Grok's 17 local tools, `AGENTS.md` / `.prong/rules/*.md` loading, Auto-review security classifier, live subagents/async wake, and `/recap` + `/goal` on top of the FreeHand runtime, while `--freehand` remains 100% pure upstream (`bash`-only, no auto `AGENTS.md`) | Best-of-both default experience without breaking upstream `--freehand` parity |
| **Assistant Item Shape in `transcript.json`** | Stores native Responses `message` items | Stores `{"role": "assistant", "content": "<text>"}` (`EasyInputMessageParam`) while reading both string and `[{"type":"output_text","text":...}]` arrays | Compatible with strict Pydantic Responses servers (vLLM/SGLang/OpenAI) and simpler for models to edit |
| **Harness Meter Formatting** | Raw integer token counts + `elapsed` | Compact `k`/`M` token counts & `m`/`s` elapsed (PR #44); `--freehand` retains `elapsed` for upstream compatibility, while default `prong` omits wall-clock `elapsed` (PR #50). Rendered in TUI as muted `HarnessNote` rather than a thought block (PR #37) | Concise, readable turn meter without wall-clock noise across resumed sessions |
| **Subagent Self-Invocation Prompt** | `prompt.md` has no subagent line | `--freehand` adds one line in `FREEHAND_PROMPT_TEMPLATE` instructing headless self-invocation via `{own_cmd} --freehand -p "<task>"`; default `prong` uses the native `task` subagent tool | Prevents models from spawning unrelated local CLIs on `PATH` |
| **Session Deletion** | Soft-delete to `$FREEHAND_HOME/trash/` with `.trashed-at` | **Direct hard delete** (`delete_session`, NFS-safe tombstone rename), still guarded by non-blocking `.state/session.lock` | Simplified & symmetric across all 3 modes; no trash management needed |
| **Read-Only Home Creation** | `auth.home()` calls `mkdir(0o700)` on every read | `freehand_home()` is pure path computation; `ensure_private_dir()` runs only on write paths | Read-only commands & idle startups never create `~/.freehand` |
| **Nested Git Repos in Snapshots** | `git add -A` can abort on freshly `git init`'d empty sub-repos (`does not have a commit checked out`) | `write_exclude_file()` automatically excludes nested `.git` directories/worktrees (PR #47) | Prevents snapshot failures when workspaces contain nested repositories |
| **Snapshot 3-Way Conflict Merge** | `snapshots.py:plan()` runs 3-way merge against `end` commit and raises `SnapshotConflict` if user edited lines post-turn | Records `end` commit via `finish()`, but `rewind_at_position()` directly restores `target.commit` (supports `All` / `ConversationOnly` / `FilesOnly`) | Simpler initial port; `end` field is already stored so 3-way conflict checking can be added later without schema changes |
| **First-Message `<context>` Injection** | `session.py:context_block()` prepends `<environment>`, `AGENTS.md`, skills, and MCP notes to message 1 | Disabled in `--freehand` (pure ~200-word prompt; reader still strips `</context>` when displaying upstream FreeHand sessions); `AGENTS.md` / `.prong/rules/*.md` auto-loading is enabled in default `prong` and `--grok` | Keeps `--freehand` strictly minimal while supporting project instructions in default `prong` |
| **Image Viewing via `transcript.json`** | `imagefiles.py` captures image parts added to `transcript.json` | Not ported (text + `bash` focus) | Avoids image decoding dependencies |
| **Compaction (`compaction.rs`)** | `runtime/compaction.py` adapted from `pi-mono` (MIT) | Original pure-Rust implementation aligned 1:1 with upstream FreeHand's `<summary>` envelope, split-turn cutting, 2,000-char output truncation, reasoning skip/strip, pre-compaction archive, and edge-of-window + server-overflow fallback, plus budgeted rolling chunking for already-overflowed histories (PR #71) | Decouples `--freehand` & default `prong` session management cleanly from `--grok`'s `xai-grok-compaction`, ensures bidirectional `~/.freehand/` summary interoperability, and introduces zero third-party `pi-mono` code |

---

## 5. Upstream Sync Playbook (`microsoft/FreeHand`)

1. **Check upstream changes since `d1b0e38f9e0e`:**
   Inspect commits touching only the 5 core files:
   - `src/freehand/prompt.md` → `freehand/store.rs` (`FREEHAND_PROMPT_TEMPLATE`, keep `{own_cmd}` line; review whether changes also apply to `PRONG_PROMPT_TEMPLATE`)
   - `src/freehand/session.py` → `freehand/store.rs` (watch for new fields in `session.json` / `messages.json`)
   - `src/freehand/snapshots.py` → `freehand/snapshots.rs` (watch for `snapshots.json` schema changes, git exclude rules — preserve nested `.git` exclusion — or 3-way merge improvements)
   - `src/freehand/runtime/agent.py` → `freehand/runtime.rs` (watch for `transcript.json` edit handling, `last_good` rollback edge cases, meter formatting, and Responses API streaming updates)
   - `src/freehand/runtime/compaction.py` → `freehand/compaction.rs` (watch for cut-point, `<summary>` envelope, overflow matching, or edge-fallback behavioral updates; re-implement in original pure Rust without copying `pi-mono` code)
2. **Ignore upstream commits** touching `web/`, `desktop/`, `daemon.py`, `server.py`, `mcp.py`, `copilot*.py`, `providers.py` (Anthropic/Chat Completions), or `auth.py` (ChatGPT/Google OAuth).
3. **Post-sync verification checklist:**
   - Run `cargo test --locked -p xai-grok-shell --test freehand_tests --test protected_target_cd_tests` (all 47 + 1 tests pass, covering `upstream_freehand_session_bidirectional_compat`, `mid_turn_transcript_self_edit_preserves_tail_and_last_good`, `rollback_merge_preserves_current_prompt_and_pending_tool_output`, `compaction_*`, `manual_compact_handles_oversized_history_*`, `auto_compacts_and_retries_seamlessly_on_server_context_overflow`, `sse_response_failed_*`, `external_git_snapshots_*`, `snapshot_checkpoint_skips_nested_empty_git_repo_without_failing`, `unbounded_tool_rounds_*`, `classifier_transcript_*`, `bearer_validation_*`, `corrupt_meta_recovers_turn_number_*`, `lossless_journal_*`, `journal_export_*`, `rate_limit_*`, `auto_mode_fast_path_*`, `host_scoped_ssh_allow_rule_*`, and `prong_send_subagent_message_*`).
   - Verify `THIRD_PARTY_NOTICES.md` still reflects all upstream copyrights/licenses accurately.
