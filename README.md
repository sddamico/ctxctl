# ctxctl

Cross-harness context visibility and post-compaction archive recall for **Claude Code**, **Codex**, and **Antigravity (`agy`)**.

When a long coding session compacts, native compaction summaries drop exact file paths, identifiers, and earlier decisions. `ctxctl` indexes each session's transcript locally into a redacted per-session SQLite FTS5 archive, injects a one-line factual context meter and confirmed `ArtifactTrail` across compaction boundaries, and exposes three read-only MCP tools (`context_inspect`, `context_search`, `context_read`) scoped strictly to the calling session.

No HTTP proxy, no `ANTHROPIC_BASE_URL` hijack, and no broken prompt caching.

## What you gain

On a frozen held-out replay benchmark of 12 real multi-compaction coding sessions (Claude Code and Codex, 36 deterministic probes strictly `<= t_cut`, evaluated on `opus` via `ctxctl-eval`), adding `ctxctl` raises post-compaction recall from **32.2% to 92.6%** (**`+60.4 pp`**, 95% CI `[+51.9, +68.5]`):

| Setup | Overall | Artifact Trail | Exact ID | Human Ask | Total $ |
| --- | ---: | ---: | ---: | ---: | ---: |
| Native compaction alone (baseline) | 32.2% | 28.9% | 0.0% | 75.0% | $4.344 |
| **Native compaction + `ctxctl`** | **92.6%** | **100.0%** | **93.3%** | 86.1% | $6.435 |
| Clean-slate checkpoint, no lookup | 56.9% | 100.0% | 6.7% | 87.5% | $5.807 |
| Clean-slate checkpoint + lookup (proxy reset) | 87.5% | 100.0% | 80.0% | 87.5% | $6.533 |

- **Complete file trail after compaction**: `ArtifactTrail` recovery jumps from `28.9%` to `100.0%` (`+71.1 pp`), with confirmed `Edit`/`Write` tracking scoped strictly to the session
- **Exact identifiers stop disappearing**: paths, ticket keys, and earlier details dropped from compaction summaries jump from `0.0%` to `93.3%` via `context_search` and `context_read`
- **Original user goals survive repeated compactions**: recall of the initial request improves from `75.0%` to `86.1%`
- **Live context awareness**: a one-line `[ctx]` meter tracks active window %, cache read rate, and estimated API-equivalent cost without manual `/context` checks
- **No proxy required**: we also benchmarked replacing native compaction with a clean-slate proxy reset (`clear+lookup`); native compaction + `ctxctl` beat it by `+5.1 pp` at lower cost without breaking prompt caching or `ANTHROPIC_BASE_URL`

See [docs/phase2-eval-report.md](docs/phase2-eval-report.md) for the full evaluation report and predeclared decision gates.

## What it provides

### MCP tools (`ctxctl mcp`)
- `context_inspect`: current token usage, compaction count, heaviest archived events (`detail: "largest"` | `"turns"` | `"summary"`), or mutation-prioritized confirmed `ArtifactTrail` + separate shared `WorkspaceSnapshot` (`detail: "trail"`)
- `context_search`: explicit `mode: "literal"` (trigram substring search for exact paths, ticket keys, SHAs) or `mode: "fts"` (BM25 full-text search) with optional `provenance` filter
- `context_read`: cursor-paginated slice of any archived event by `event_seq`

Every retrieved snippet and event slice is redacted on read and framed in `<archived-transcript-excerpt untrusted="true">...</archived-transcript-excerpt>` tags.

### Lifecycle hooks & per-call session isolation
- **Claude Code**: `PreToolUse` binds `tool_use_id -> (session_id, agent_id, transcript_path)` so concurrent sessions and in-process teammates sharing one `cwd` stay isolated; `PostToolBatch` and `UserPromptSubmit` emit a factual `[ctx]` meter at most once per turn; `PreCompact` + `SessionStart` (`compact` / `clear`) inject the session's confirmed `ArtifactTrail`, `WorkspaceSnapshot`, and archive lookup pointer
- **Codex**: `_meta["threadId"]` binds each MCP call directly; `UserPromptSubmit` emits the `[ctx]` meter and `SessionStart` (`compact`) injects post-compaction state
- **Antigravity (`agy`)**: `_meta["antigravity.google/conversation_id"]` and `_meta["antigravity.google/artifacts_dir"]` bind each MCP call directly, and `PreInvocation` emits the `[ctx]` meter once per turn (`invocationNum == 0`, set `CTXCTL_AGY_METER=0` to disable)

### CLI commands
- `ctxctl mcp`: stdio MCP server (zero ingest on boot; indexes lazily on first tool call)
- `ctxctl hook <claude|codex|agy> <event>`: harness lifecycle hook entrypoints
- `ctxctl doctor <claude|codex|agy>`: verify state permissions, harness binaries, and plugin config
- `ctxctl inspect <claude|codex|agy> <session-id>`: inspect an archived session from the terminal
- `ctxctl purge [--session <id> | --older-than <days> | --all]`: atomically unlink per-session SQLite archives

## Install

### 1. Install the binary

With [mise](https://mise.jdx.dev/) (prebuilt release binaries for macOS and Linux, arm64 and x86_64):

```toml
# ~/.config/mise/config.toml
"github:sddamico/ctxctl" = "0.1.2"
```

Or from source with Cargo:

```bash
cargo install --git https://github.com/sddamico/ctxctl ctxctl
```

### 2. Install the plugin

This repository is a multi-harness plugin marketplace (`./plugin` via `.claude-plugin/marketplace.json`).

**Claude Code**:

```bash
claude plugin marketplace add https://github.com/sddamico/ctxctl.git
claude plugin install ctxctl@ctxctl
```

**Codex**:

```bash
codex plugin marketplace add https://github.com/sddamico/ctxctl.git
codex plugin add ctxctl@ctxctl
```

**Antigravity (`agy`)**:

```bash
agy plugin install /path/to/ctxctl/plugin
```

Verify per harness:

```bash
ctxctl doctor claude
ctxctl doctor codex
ctxctl doctor agy
```

## Privacy & storage

- State lives under `$CTXCTL_STATE_DIR` (defaults to `$XDG_STATE_HOME/ctxctl` or `~/.local/state/ctxctl`) with `0700` directory permissions and `0600` SQLite files
- `ctxctl` stores **no second raw copy** of transcripts: only contentless FTS5 indexes, byte offsets, and `ToolEffect` metadata are persisted; `context_search` and `context_read` re-read exact spans from the source transcript and run the redactor before returning text
- `ctxctl purge --session <id>` or `ctxctl purge --all` unlinks the per-session database (`sessions/<hash>.db` + WAL/SHM) immediately

## Development

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p xtask -- plugins --check
```

## License

MIT
