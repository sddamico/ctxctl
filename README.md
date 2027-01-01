# ctxctl

Context meter and post-compaction transcript archive for Claude Code, Codex, and Antigravity (`agy`).

When a long coding session compacts, native compaction summaries drop exact file paths, identifiers, and earlier decisions. `ctxctl` builds a local, redacted SQLite FTS5 index for each session's transcript and exposes three read-only MCP tools (`context_inspect`, `context_search`, `context_read`) scoped to the calling session. Lifecycle hooks emit a one-line `[ctx]` meter (active window %, cache read rate, and estimated API-equivalent cost, without manual `/context` checks) and carry the session's `ArtifactTrail` across compactions. It runs through hooks and a stdio MCP server with no HTTP proxy or `ANTHROPIC_BASE_URL` override, so prompt caching stays intact.

## Benchmark

Evaluated on a frozen held-out replay set of 12 real multi-compaction coding sessions (36 deterministic probes at events `<= t_cut`, via `ctxctl-eval`, which is at tag `v0.1.19`) across all three supported harnesses using standard-tier models. Adding `ctxctl` to native compaction raises overall post-compaction recall by `+45.6 pp` to `+60.4 pp`:

| Harness (Model) | Native Only | Native + `ctxctl` | Lift (95% CI) | Artifact Trail | Exact ID | Human Ask | Proxy Reset (`clear+lookup`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code (`opus`) | 32.2% | 92.6% | +60.4 pp `[+51.9, +68.5]` | 28.9% -> 100.0% | 0.0% -> 93.3% | 75.0% -> 86.1% | 87.5% (`-5.1 pp`) |
| Antigravity (`gemini-4-neon-medium`) | 32.2% | 89.7% | +57.5 pp `[+48.7, +65.7]` | 28.9% -> 97.8% | 0.0% -> 93.3% | 75.0% -> 79.2% | 90.3% (`+0.6 pp`) |
| Codex (`gpt-6.2-sol`) | 37.2% | 82.8% | +45.6 pp `[+37.2, +53.9]` | 48.9% -> 97.8% | 0.0% -> 80.0% | 75.0% -> 75.0% | 82.8% (`+0.0 pp`) |

Session-scoped `Edit`/`Write` tracking brings `ArtifactTrail` recovery to 97.8%-100.0% across all three harnesses, and archive lookup via `context_search` and `context_read` recovers paths, ticket keys, and earlier details dropped from compaction summaries (0.0% baseline on all three harnesses -> 80.0%-93.3%). Replacing native compaction with a clean-slate proxy reset (`clear+lookup`) produced no gain at `k >= 3` on any harness (`-1.9 pp` on Claude Code, `+0.0 pp` on Antigravity, `+0.0 pp` on Codex), so `ctxctl` keeps native compaction intact.

In paired live-coding runs via Harbor (`gpt-6.2-sol`), `ctxctl` showed zero regressions or overhead across 12 tasks that stayed below Codex's 475k compaction threshold (`hard12` + `swe-marathon`). When compaction was forced at 30k tokens across 4 multi-file tasks (`sqlfmt`, `helm`, `stripe-clone`, `zstd-decoder`), `ctxctl`'s post-compaction hook fired on all 16 compactions and improved every pair on tokens and speed (`-7.9%` input tokens, `-10.6%` output tokens, `-9.4%` wall time, `4/4` vs. `3/4` pass; small `N = 4` sample). Those runs used a version whose Codex trail listed commands but not edited files.

See [docs/phase2-eval-report.md](docs/phase2-eval-report.md) for the full 4-arm per-harness tables, Harbor coding results, cost numbers, isolation setup, and predeclared decision criteria.

## What it provides

### MCP tools (`ctxctl mcp`)

- `context_inspect`: current token usage and compaction count, with the heaviest archived events (`detail: "largest"`), the session's events in order from its first (`"turns"`), the transcript rows that `ctxctl` couldn't read (`"summary"`), or the `ArtifactTrail` (edits and writes first, including files that shell commands write, each `attempted` or `confirmed`) plus a separate shared `WorkspaceSnapshot` (`"trail"`)
- `context_search`: `mode: "literal"` (the default: trigram substring search for exact paths, ticket keys, and SHAs) or `mode: "fts"` (BM25 full-text search), with an optional `provenance` filter
- `context_read`: cursor-paginated slice of any archived event by `event_seq`

An answer never takes more than its harness shows inline. `items_omitted`, `hits_omitted` and `trail_omitted` count what was left out, and a page of `context_read` can stop before `max_chars`, with a `next_cursor` that goes on from there. A search also counts the `unreadable_events` that match but whose transcript has since changed. Wrong arguments get an error that says what the tool takes.

Every retrieved snippet and event slice is redacted on read and wrapped in `<archived-transcript-excerpt untrusted="true">...</archived-transcript-excerpt>` tags. If the text holds such a tag itself, a `\` after its `<` keeps it from closing the frame.

### Lifecycle hooks and session isolation

#### Claude Code

`PreToolUse` binds `tool_use_id -> (session_id, agent_id, transcript_path)` so concurrent sessions and in-process teammates sharing one `cwd` stay isolated. `PostToolBatch` and `UserPromptSubmit` emit the `[ctx]` meter at most once per turn. `PreCompact` indexes the session and captures its `WorkspaceSnapshot`, and `SessionStart` (`compact`) injects the `ArtifactTrail`, `WorkspaceSnapshot`, and archive lookup pointer.

#### Codex

`_meta["threadId"]` binds each MCP call directly. `UserPromptSubmit` emits the `[ctx]` meter and `SessionStart` (`compact`) injects post-compaction state.

#### Antigravity (`agy`)

`_meta["antigravity.google/conversation_id"]` and `_meta["antigravity.google/artifacts_dir"]` bind each MCP call directly. `PreInvocation` emits the `[ctx]` meter once per turn (`invocationNum == 0`; set `CTXCTL_AGY_METER=0` to disable).

#### Compaction limits

The meter and `context_inspect` measure a session against its model's window, or against the point where it compacts if you set a lower one, and name which: `50.0k/1.0M (5% of window)` or `50.0k/200.0k (25% of limit in user config.toml)`. They read these settings, highest precedence first:

| Harness | Settings |
|---|---|
| Claude Code | `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, then `autoCompactWindow` for the model (which `/autocompact` saves) or for every model in `managed-settings.json`, `.claude/settings.local.json`, `.claude/settings.json` and `~/.claude/settings.json`. For a model that Claude Code doesn't recognize, such as a gateway alias or a local model, `CLAUDE_CODE_MAX_CONTEXT_TOKENS` is the window |
| Codex | `model_auto_compact_token_limit` in a trusted project's `.codex/config.toml`, `$CODEX_HOME/config.toml` and `/etc/codex/config.toml` |
| Antigravity | `AGY_CLI_AUTO_COMPACT_OVERRIDE`, its only one |

No harness tells its hooks, MCP servers or transcripts which limit is in force, so `ctxctl` can't see:

- **Flags for one session**: Claude Code's `--autocompact` and `--settings`, and Codex's `-c` and `--profile`. The meter still names the file it read, which the flag overrides
- **Where a session compacts if you set nothing**: about 400k tokens on Claude Code's 1M models, 90% of the full window on Codex, and a point that Antigravity sets for each model. The meter shows the window
- **Limits delivered by an organization**, other than in `managed-settings.json`
- **`autoCompactWindow` in a Claude Code subagent's frontmatter**, and `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`

### CLI commands

- `ctxctl mcp`: stdio MCP server (no ingest on boot; indexes lazily on first tool call)
- `ctxctl hook <claude|codex|agy> <event>`: harness lifecycle hook entrypoints
- `ctxctl doctor <claude|codex|agy>`: check the archive's permissions, the harness binary and its ctxctl plugin. It only reads, and exits 1 if a check says `[fail]`
- `ctxctl inspect [--json]`: list the archived sessions, with how many rows of each transcript ctxctl could not read
- `ctxctl purge [--session <id> | --older-than <days> | --all]`: delete sessions' SQLite archives and everything the registry holds about them. `<id>` is a session's ID as `ctxctl inspect` lists it, such as `claude:<session_id>`

## Install

### 1. Install the binary

With [mise](https://mise.jdx.dev/) (prebuilt release binaries for Linux, arm64 and x86_64, and for Macs with Apple silicon and macOS 15 or later):

```toml
# ~/.config/mise/config.toml
"github:sddamico/ctxctl" = "0.1.19"
```

Or from source, with [Blood](https://github.com/anomalyco/blood) 0.0.30 and Clang 16 or later. Blood doesn't run on Intel Macs:

```bash
git clone https://github.com/sddamico/ctxctl && cd ctxctl/blood
blood build ctxctl.main --release -o ~/.local/bin/ctxctl
```

### 2. Install the plugin

This repository is a multi-harness plugin marketplace (`./plugin` via `.claude-plugin/marketplace.json`).

#### Claude Code

```bash
claude plugin marketplace add https://github.com/sddamico/ctxctl.git
claude plugin install ctxctl@ctxctl
```

#### Codex

```bash
codex plugin marketplace add https://github.com/sddamico/ctxctl.git
codex plugin add ctxctl@ctxctl
```

Then run `/hooks` in Codex and trust ctxctl's two hooks. Do it again after each update of the plugin: Codex skips the hooks of a plugin that changed since you trusted them. `ctxctl doctor codex` says when that happened.

#### Antigravity (`agy`)

```bash
agy plugin install /path/to/ctxctl/plugin
```

Verify per harness:

```bash
ctxctl doctor claude
ctxctl doctor codex
ctxctl doctor agy
```

## Privacy and storage

State lives under `$CTXCTL_STATE_DIR` (defaults to `$XDG_STATE_HOME/ctxctl` or `~/.local/state/ctxctl`) with `0700` directory permissions and `0600` SQLite files.

`ctxctl` stores no second copy of transcripts. A session's archive holds contentless FTS5 indexes, the byte offsets of its events, its `ArtifactTrail` (redacted), the names of its tools and models and the IDs of its replies and tool calls (as the transcript has them), its token usage, and the types of the rows that `ctxctl` couldn't read. `registry.db` holds each session's ID, transcript path and `WorkspaceSnapshot`s. `context_search` and `context_read` re-read exact spans from the source transcript and run the redactor before returning text. Run `ctxctl purge --session <id>` or `ctxctl purge --all` to delete the session's database (every `sessions/<hash>*` file) and the session's rows in `registry.db`.

## Development

`ctxctl` is written in [Blood](https://github.com/anomalyco/blood). In `blood/`:

```bash
blood test --skip-tag binary && blood check && blood lint

# The real CLIs with a scripted model, so no account is needed
blood build ctxctl.main --release -o /tmp/ctxctl
CTXCTL_TEST_BINARY=/tmp/ctxctl blood test harness --tag binary
```

## License

MIT
