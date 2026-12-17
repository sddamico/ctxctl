# `ctxctl` Engineering Guide

`ctxctl` is a Rust CLI, MCP server, and cross-harness plugin suite giving frontier models in Claude Code, Codex, and Antigravity (`agy`) searchable access to their own session archive, pure session-scoped artifact trails, and factual context meters.

Read [GLOSSARY.md](GLOSSARY.md) before introducing or renaming domain concepts; keep it current when terms change.

## Workspace Layering (Enforced by Cargo)

```text
ctxctl-domain       Pure types, Provenance, ArtifactTrail fold, Checkpoint builder,
       ▲            PolicyLimits, ModelCatalog, Clock, sealed errors — ZERO I/O/SQLite/HTTP
       │
  ┌────┴────────────────┐
ctxctl-transcript   ctxctl-store
(pure harness       (registry.db + sessions/<key>.db, SourceReader -> RedactedText,
 JSONL parsers ->    contentless word+trigram FTS5, IngestState, ReadCutoff)
 SourceEvent +
 ToolEffect)
  ▲    ▲
  └──┬─┘
ctxctl-app          Use cases & ports (Ingest, Search, Read, Inspect, BindCall, PrepareReset)
     ▲
  ┌──┴──────────┐
ctxctl       ctxctl-eval (separate binary: Tier 1 replay/drift + Tier 2 staged A/B)
```

`xtask` generates the unified marketplace manifest and multi-harness plugin tree (`.claude-plugin/marketplace.json` and `plugin/`) and verifies them with `cargo run -p xtask -- plugins --check`.

## Non-Negotiable Architectural Rules

- **Keep `ctxctl-domain` pure**: never add SQLite, filesystem, env var, clock, HTTP, or harness dependencies to `ctxctl-domain`. Pass `Clock`, `ModelCatalog`, and `PolicyLimits` explicitly
- **No dependency cycles**: harness tool schemas stop in `ctxctl-transcript`; hook I/O lives in `ctxctl`, never in `ctxctl-transcript`
- **Bind per call, never per process**: MCP `tools/call` must resolve `SessionKey` from harness `_meta` (or declared fallback argument) and return `SessionBindingError` on miss — never fall back to `cwd`, recency, or inherited env
- **One redacted text path**: raw unredacted transcript text never leaves `ctxctl-store`. Contentless FTS5 indexes, literal confirmations, previews, reads, and checkpoint quotes all run over `RedactedText`
- **Never merge `ArtifactTrail` with `WorkspaceSnapshot`**: session tool effects and shared-checkout git state stay separate types
- **Untrusted framing at the MCP edge**: every archived snippet, read slice, and `context_inspect` preview is wrapped in `<archived-transcript-excerpt untrusted="true">`
- **Per-session SQLite isolation**: `registry.db` holds metadata/bindings; each session gets its own `sessions/<key>.db` (`0600`, inside `0700` state dir) so queries cannot cross sessions and `purge` unlinks the file atomically
- **Fast MCP startup**: `ctxctl mcp` must never ingest transcripts on startup (Claude Code's `alwaysLoad: true` runs on the session startup path)

## Commands

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
cargo run -p xtask -- plugins --check
```
