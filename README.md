<div align="center">

<img src="assets/icon.svg" alt="Prong icon" width="96" height="96">

# Prong (`prong`)

**Prong** *(named after the pronghorn antelope)* is a fast, lightweight, pure-local terminal AI coding agent derived from [`xai-org/grok-build`](https://github.com/xai-org/grok-build) with a symmetric [`microsoft/FreeHand`](https://github.com/microsoft/FreeHand)-compatible session mode.

</div>

## Design

- **Single display mode**: Scrollback-native Minimal terminal UI (inline startup, never clears prior terminal output) + headless mode (`-p` with `plain` / `json` / `streaming-json`)
- **Two explicit, upstream-compatible session modes**: `--grok` (`~/.grok/sessions/`) and `--freehand` (`~/.freehand/sessions/`) sharing one binary, one Minimal TUI, one `~/.prong/config.toml`, and one native compaction engine (`xai-grok-compaction`)
- **Single inference protocol**: OpenAI Responses API (`/v1/responses`), supporting `env_key`, dynamic `[auth_provider.<name>]` command credentials, and keyless custom `base_url` endpoints with SSE streaming and automatic non-streaming fallback
- **Zero external service lock-in**: No telemetry/OTEL/Sentry, no OAuth/cloud sync, no SQLite/MCP/LSP/Worktree/GUI or compile-time Git library (`git2`/`gix`) dependencies, and no `protoc` required to build *(only `--freehand` optionally shells out to system `git` for `/rewind` snapshots)*

## Quick install (Linux x86_64)

Install the single 100% static binary (zero glibc dependency — works on Rocky/RHEL/CentOS, Ubuntu, Debian, Alpine) with automatic SHA-256 verification:

```sh
curl -fsSL https://raw.githubusercontent.com/goooxu/prong/main/install.sh | sh
```

Optional overrides: `PRONG_VERSION=v0.3.1` (default `latest`), `PRONG_INSTALL_DIR=/usr/local/bin` (default `~/.local/bin`).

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

# Optional: set a persistent session mode so you don't need --grok / --freehand every time
# [session]
# mode = "grok"                  # "grok" or "freehand"
```

## Session modes (`--grok` vs. `--freehand`)

Session commands require an explicit session mode via `--grok` / `--freehand` / `--session-mode <grok|freehand>`, `PRONG_SESSION_MODE`, or `[session] mode` in `~/.prong/config.toml`. Both modes share the same Minimal TUI, `/resume` picker (fuzzy search + `d` / `Ctrl+D` delete), `/fork`, `/rewind`, `/rename`, `/compact`, `/model`, `/effort`, and `~/.prong/config.toml`:

| Capability | `--grok` mode | `--freehand` mode |
|---|---|---|
| **Session directory** | `$GROK_HOME/sessions/` (default `~/.grok/sessions/`, compatible with `xai-org/grok-build`) | `$FREEHAND_HOME/sessions/` (default `~/.freehand/sessions/`, compatible with `microsoft/FreeHand`) |
| **Tools** | 17 pure-local tools (`ReadFile`, `Write`, `SearchReplace`, `ListDir`, `Grep`, `Bash`, background tasks, `Monitor`, `Task`/Subagents, `TodoWrite`, `UpdateGoal`, `AskUserQuestion`) | Single `bash` tool + ~200-word minimal Bitter-Lesson prompt |
| **Context management** | Harness-managed JSONL (`chat_history.jsonl`) + automatic compaction (`xai-grok-compaction`) | Model-editable `transcript.json` with SHA-256 detection, `.state/transcript.last_good.json` rollback, per-turn meter, manual `/compact` only (`xai-grok-compaction`) |
| **File `/rewind`** | Built-in `rewind_points.jsonl` (zero Git) | External `git` CLI private snapshots (`$FREEHAND_HOME/snapshots/`) supporting `All`, `ConversationOnly`, `FilesOnly` |
| **Permissions & extensions** | Auto-review + `--allow`/`--deny` rules, local Hooks, Skills, Subagents | Direct `bash` execution, `.state/session.lock` concurrency guard |

## Usage

```sh
# Interactive Minimal terminal session (choose --grok or --freehand)
prong --grok
prong --freehand

# Headless one-shot execution
prong --grok -p "Summarize the repository structure"
prong --freehand -p "List all Rust crates" --output-format json
prong --grok -p "Run tests and fix failures" --output-format streaming-json

# Resume or export sessions (inside TUI, use /resume to browse, search, resume, or delete with d / Ctrl+D)
prong --grok -c                       # continue most recent Grok session
prong --grok -r <session-id>          # resume by ID or title
prong --freehand -c                   # continue most recent FreeHand session
prong --freehand -r <session-id>      # resume by ID, prefix, or title
prong --grok export <session-id>      # export transcript as Markdown

# Mode-independent utility commands
prong models
prong du
prong inspect
prong doctor
prong version
```

## Upstream Sync Guides

Changes relative to upstream repositories are documented for future syncing:

- [`docs/UPSTREAM_GROK_CHANGES.md`](docs/UPSTREAM_GROK_CHANGES.md) — Divergence & sync playbook relative to `xai-org/grok-build`
- [`docs/UPSTREAM_FREEHAND_CHANGES.md`](docs/UPSTREAM_FREEHAND_CHANGES.md) — Divergence & sync playbook relative to `microsoft/FreeHand`

## License & Attribution

- Licensed under the [Apache License 2.0](LICENSE).
- Third-party attributions, modification notices, and MIT license text (`microsoft/FreeHand`) are documented in [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).
- **Non-affiliation notice**: Prong is an independent open-source project and is not affiliated with, sponsored by, or endorsed by SpaceXAI / xAI or Microsoft Corporation.
