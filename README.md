<div align="center">

<img src="assets/icon.svg" alt="Prong icon" width="96" height="96">

# Prong (`prong`)

**Prong** *(named after the pronghorn antelope)* is a fast, lightweight, pure-local terminal AI coding agent derived from [`xai-org/grok-build`](https://github.com/xai-org/grok-build) with a symmetric [`microsoft/FreeHand`](https://github.com/microsoft/FreeHand)-compatible session mode.

</div>

## Design

- **Single display mode**: Scrollback-native Minimal terminal UI (inline startup, never clears prior terminal output; thinking blocks hidden by default with live `Thinking…` status, opt-in via `/config`) + headless mode (`-p` with `plain` / `json` / `streaming-json`)
- **Default Prong mode + two upstream-compatible modes**: Plain `prong` (`~/.prong/sessions/`) combines FreeHand's transparent Bitter-Lesson runtime & rolling compaction with Grok's 17 pure-local tools, `AGENTS.md` / `.prong/rules/*.md` loading, and full security review (`--allow`/`--deny` + Auto-review); `--grok` (`~/.grok/sessions/`, powered by `xai-grok-compaction`) and `--freehand` (`~/.freehand/sessions/`, pure-Rust FreeHand-aligned compaction) remain upstream-compatible — all sharing one binary, one Minimal TUI, and one `~/.prong/config.toml`
- **Single inference protocol**: OpenAI Responses API (`/v1/responses`), supporting `env_key`, dynamic `[auth_provider.<name>]` command credentials, keyless custom `base_url` endpoints, and keyless `GET /v1/models` multi-model auto-discovery (`[endpoints] models_base_url`) with SSE streaming and automatic non-streaming fallback
- **Zero external service lock-in**: No telemetry/OTEL/Sentry, no OAuth/cloud sync, no SQLite/MCP/LSP/Worktree/GUI or compile-time Git library (`git2`/`gix`) dependencies, and no `protoc` required to build *(default `prong` and `--freehand` optionally shell out to system `git` for `/rewind` snapshots)*

## Quick install (Linux x86_64)

Install the single 100% static binary (zero glibc dependency — works on Rocky/RHEL/CentOS, Ubuntu, Debian, Alpine) with automatic SHA-256 verification:

```sh
curl -fsSL https://raw.githubusercontent.com/goooxu/prong/main/install.sh | sh
```

Optional overrides: `PRONG_VERSION=v0.1.9` (default `latest`), `PRONG_INSTALL_DIR=/usr/local/bin` (default `~/.local/bin`).

Or download the archive directly from [GitHub Releases](https://github.com/goooxu/prong/releases):

```sh
mkdir -p ~/.local/bin
curl -fsSL https://github.com/goooxu/prong/releases/latest/download/prong-x86_64-unknown-linux-musl.tar.gz \
  | tar -xz -C ~/.local/bin prong
prong --version
```

## Building from source

Requires Rust (toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml)):

```sh
# Standard native build
cargo build -p xai-grok-pager-bin --release
# Output binary: target/release/prong

# Portable 100% static Linux x86_64 binary (zero glibc dependency)
CC_x86_64_unknown_linux_musl=musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-fuse-ld=lld" \
cargo build -p xai-grok-pager-bin --release --target x86_64-unknown-linux-musl
```

Verify the binary:

```sh
./target/release/prong --version
./target/release/prong --help
```

## Configuration

Prong stores unified configuration in `~/.prong/` (overridable via `PRONG_HOME`), with project-level overrides in `.prong/` (`config.toml`, `hooks/`, `skills/`, `agents/`). Running `prong` without any credentials prints a first-run configuration guide automatically.

Example `~/.prong/config.toml` for any OpenAI Responses API endpoint:

```toml
[models]
default = "my-model"

[model.my-model]
base_url = "https://api.example.com/v1"
model = "my-model"
env_key = "OPENAI_API_KEY"       # omit for keyless local/internal endpoints

# Or fetch short-lived tokens dynamically (1Password, pass, Keychain, SSO CLI):
# auth_provider = "vault"
#
# [auth_provider.vault]
# command = "op"
# args = ["read", "op://Private/OpenAI/credential"]
# token_ttl_secs = 3600

# Optional: override the default session mode ("prong" is the default)
# [session]
# mode = "prong"                 # "prong", "grok", or "freehand"
#
# Optional: return PolicyDeny with rewrite guidance on Auto-review classifier blocks
# instead of prompting interactively (up to 3 consecutive / 20 total denials)
# [auto_mode]
# deny_instead_of_prompt = true  # default: false
```

## Session modes (`prong` default vs. `--grok` vs. `--freehand`)

Plain `prong` launches the default **Prong mode** (`~/.prong/sessions/`). Pass `--grok` or `--freehand` (or set `PRONG_SESSION_MODE` / `[session] mode` in `~/.prong/config.toml`) to switch to upstream-compatible storage and behavior. All three modes share the same Minimal TUI, `prong -r` session picker (fuzzy search + `d` delete), `/fork`, `/rewind`, `/rename`, `/compact`, `/model`, `/effort`, `/context-window`, and `~/.prong/config.toml`:

| Capability | Default `prong` mode | `--grok` mode | `--freehand` mode |
|---|---|---|---|
| **Session directory** | `$PRONG_HOME/sessions/` (default `~/.prong/sessions/`, Prong-native) | `$GROK_HOME/sessions/` (default `~/.grok/sessions/`, compatible with `xai-org/grok-build`) | `$FREEHAND_HOME/sessions/` (default `~/.freehand/sessions/`, compatible with `microsoft/FreeHand`) |
| **Tools** | 17 pure-local Grok tools (`read_file`, `search_replace`, `write`, `list_dir`, `grep`, `run_terminal_cmd`, background tasks, `monitor`, `task`/Subagents, `todo_write`, `update_goal`, `ask_user_question`) + concise ~300-word Bitter-Lesson prompt | Same 17 pure-local tools + full Grok prompt, Hooks, and Skills | Single `bash` tool + ~200-word minimal Bitter-Lesson prompt |
| **Context management** | Model-editable `transcript.json` with SHA-256 detection, `.state/transcript.last_good.json` rollback, per-turn meter, manual `/compact` + FreeHand-aligned edge/overflow rolling compaction (`<summary>` envelope, chunked for oversized histories) | Harness-managed JSONL (`chat_history.jsonl`) + automatic compaction (`xai-grok-compaction`) | Model-editable `transcript.json` with SHA-256 detection, `.state/transcript.last_good.json` rollback, per-turn meter, manual `/compact` + FreeHand-aligned edge/overflow rolling compaction (`<summary>` envelope, chunked for oversized histories) |
| **File `/rewind`** | External `git` CLI private snapshots (`$PRONG_HOME/snapshots/`) supporting `All`, `ConversationOnly`, `FilesOnly` | Built-in `rewind_points.jsonl` (zero Git) | External `git` CLI private snapshots (`$FREEHAND_HOME/snapshots/`) supporting `All`, `ConversationOnly`, `FilesOnly` |
| **Logo & title accent** | Sky → Teal → Emerald (`#0EA5E9 → #14B8A6 → #10B981`) | Amber → Orange → Coral (`#F59E0B → #F97316 → #F43F5E`) | Violet → Indigo → Orchid (`#A855F7 → #6366F1 → #D946EF`) |
| **Permissions & safety** | Full Grok security review (Auto-review LLM classifier + `GatePreflight` + `--allow`/`--deny` + interactive TUI approval) + `AGENTS.md` / `.prong/rules/*.md` + `.state/session.lock` | Full Grok security review + `AGENTS.md` + local Hooks, Skills, Subagents | Direct `bash` execution + `.state/session.lock` |

## Usage

```sh
# Interactive Minimal terminal session
prong                                 # default mode (~/.prong/sessions/, 17 tools + Auto-review)
prong --grok                          # Grok-compatible mode (~/.grok/sessions/)
prong --freehand                      # FreeHand-compatible mode (~/.freehand/sessions/)

# Headless one-shot execution
prong -p "Summarize the repository structure"
prong --freehand -p "List all Rust crates" --output-format json
prong --grok -p "Run tests and fix failures" --output-format streaming-json

# Resume or export sessions (bare `-r` opens the interactive session picker; delete with `d`)
prong -r                              # pick from current directory sessions
prong -c                              # continue most recent session
prong -r <session-id>                 # resume by ID, prefix, or title
prong export <session-id>             # export transcript as Markdown

# Mode-independent utility commands
prong --setup                         # print ~/.prong/config.toml examples
prong --version
prong models
prong du
prong inspect
prong doctor
```

## Upstream Sync Guides

Changes relative to upstream repositories are documented for future syncing:

- [`docs/UPSTREAM_GROK_CHANGES.md`](docs/UPSTREAM_GROK_CHANGES.md) — Divergence & sync playbook relative to `xai-org/grok-build`
- [`docs/UPSTREAM_FREEHAND_CHANGES.md`](docs/UPSTREAM_FREEHAND_CHANGES.md) — Divergence & sync playbook relative to `microsoft/FreeHand`

## License & Attribution

- Licensed under the [Apache License 2.0](LICENSE).
- Third-party attributions, modification notices, and MIT license text (`microsoft/FreeHand`) are documented in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).
- **Non-affiliation notice**: Prong is an independent open-source project and is not affiliated with, sponsored by, or endorsed by SpaceXAI / xAI or Microsoft Corporation.
