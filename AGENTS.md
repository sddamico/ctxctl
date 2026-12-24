# `ctxctl` Engineering Guide

`ctxctl` is a Rust CLI, MCP server and plugin for Claude Code, Codex and Antigravity (`agy`). It gives an agent a searchable archive of its own session, the trail of files that session touched, and a one-line context meter.

Read [GLOSSARY.md](GLOSSARY.md) before introducing or renaming a domain concept, and update it when terms change. `CLAUDE.md` is a symlink to this file.

## Workspace layering

Cargo enforces the direction of these dependencies:

```text
ctxctl-domain       Pure types, Provenance, ArtifactTrail fold, redaction, checkpoint builder,
       ▲            PolicyLimits, ModelCatalog, Clock, sealed errors. No I/O, SQLite or HTTP
       │
  ┌────┴────────────────┐
ctxctl-transcript   ctxctl-store
(pure harness       (registry.db + sessions/<key>.db, SourceReader -> RedactedText,
 JSONL parsers ->    contentless word+trigram FTS5, IngestState, ReadCutoff)
 SourceEvent +
 ToolEffect)
  ▲    ▲
  └──┬─┘
ctxctl-app          Use cases (ingest, inspect, search, read, bind call, meter,
     ▲              post-compaction context), config and compaction limits
  ┌──┴──────────┐
ctxctl       ctxctl-eval
(MCP, hooks, (separate binary: replay evals)
 CLI, doctor)
```

`xtask` generates `.claude-plugin/marketplace.json` and everything under `plugin/`. Change the generator, never its output, then run `cargo run -p xtask -- plugins`.

## Architectural rules

- **Keep `ctxctl-domain` pure**: no SQLite, filesystem, env var, system clock, HTTP or harness dependencies. Pass `Clock`, `ModelCatalog` and `PolicyLimits` in
- **No dependency cycles**: harness tool schemas stop in `ctxctl-transcript`; hook I/O lives in `ctxctl`
- **Bind per call, never per process**: one MCP process can serve several sessions. Every `tools/call` resolves its `SessionKey` from the harness's `_meta` and returns `SessionBindingError` on a miss. Never fall back to `cwd`, recency or inherited env
- **One redacted text path**: raw transcript text never leaves `ctxctl-store`. Indexing, literal matching, previews, reads and quotes all use `RedactedText`, and the trail stores `ToolEffect::redacted`
- **No second copy of transcripts**: the FTS5 indexes are contentless. Reads go back to the source transcript and redact again
- **Never merge `ArtifactTrail` with `WorkspaceSnapshot`**: several sessions can share a checkout, so git state can't be attributed to one of them
- **Only `Human` provenance is quoted as a user instruction**: it takes an explicit human origin in the transcript. Hook output, peers and reminders are never `Human`
- **Frame archived text as untrusted**: wrap every snippet, read slice and `context_inspect` preview in `<archived-transcript-excerpt untrusted="true">`
- **One SQLite file per session**: `registry.db` holds metadata and bindings; each session gets `sessions/<key>.db` (`0600`, in a `0700` state dir), so queries can't cross sessions and `purge` deletes the file
- **Ingest in one write transaction**: hooks and MCP calls can ingest the same session at once. `ingest_session` takes the write lock before it reads the checkpoint, and a rebuild erases the old archive's text inside that transaction, so one that stops partway leaves the old archive to rebuild again
- **Fast MCP startup**: `ctxctl mcp` never ingests on startup, because Claude Code's `alwaysLoad: true` puts it on the session startup path
- **Raise `parser_version` when a parser changes, and `REDACTOR_VERSION` when a redaction rule does**: archives indexed by the old one are then rebuilt on their next use
- **Bound tool output**: a long session's trail ran to 386 KB before it was capped. Keep edits and creates ahead of reads and execs, drop the earliest first, and report what was omitted. `PolicyLimits::tool_result_max_bytes` is what each harness shows inline, and `InspectReport::fit_trail` keeps the trail's whole result within it
- **Keep hook output under 10,000 bytes**: past that, Claude Code and Codex save it to a file and show the agent only a preview. `PolicyLimits::post_compact_max_bytes` covers the whole post-compaction message
- **MCP tools stay read-only**: keep their `readOnlyHint` annotations, or Codex asks for approval on every call

## Lints

The root `Cargo.toml` denies the clippy lints that catch bugs: panics, lossy casts, overflow, dropped errors, `_` arms that hide a new enum variant, and hash-order output. Style lints aren't the point, so don't add them.

- Fix what a lint flags. If the code is right as written, put `#[expect(clippy::..., reason = "...")]` on the smallest scope; `#[allow]` is denied
- Let rusqlite convert integers (`r.get::<_, u64>(0)`) instead of casting. It reports a value that doesn't fit
- Take the time from `Clock`. `SystemTime::now` is denied outside `SystemClock`
- Never print to stdout in the library crates or `mcp.rs`. It carries the MCP protocol and the hooks' answers
- Hooks report a failure on stderr and still exit 0, even when the archive won't open or the input doesn't parse. `run_hook` returns nothing, so `main` has no failure to pass on. Read a field that the harness always sends with `required`, and any other result with `succeeded`

## Decisions

Don't reopen these without new evidence. The numbers are in [docs/phase2-eval-report.md](docs/phase2-eval-report.md).

- **No proxy, and no `clear_context` tool**: replacing native compaction with a full reset gained nothing at `k >= 3` on any harness (`-1.9 pp` to `+0.0 pp`) against a `+5 pp` gate. Never set `ANTHROPIC_BASE_URL`; it also breaks Claude Code Remote Control
- **No edits to earlier history**: Anthropic checks that everything before a thinking block is unchanged, and rewriting the prompt cache costs more than a small edit saves
- **No self-compaction tool**: when this was checked in December 2026, no harness offered a supported way for a tool or hook to trigger compaction. Revisit if one does
- **The meter states facts**: no warnings, thresholds or advice to compact. It stays on by default in all three harnesses
- **Read limits from the harness, never from our own setup**: `ModelCatalog` holds only hosted models, which are the same for everyone. Local models, gateway aliases and personal caps come from the harness's own settings through `ContextLimits`
- **All three harnesses ship together**: a feature covers Claude Code, Codex and `agy`, or the README says which one can't support it and why
- **Out of scope**: vector memory, token-level prompt compression, and automatic summarizers for weaker models

## Harness facts

Schemas and `_meta` keys come from live captures in [docs/phase0-verification.md](docs/phase0-verification.md). Harnesses change between versions, so capture real output before relying on a new field, and add a scrubbed fixture under `tests/fixtures/`.

- No harness reports the compaction limit in force. `ContextLimits` reads the settings files, and a flag such as `--autocompact` or `-c` can override them unseen, so always show where a limit was read
- Claude Code writes an empty `tool_result` when an `Edit` or `Write` succeeds. It still confirms the effect
- Claude Code's hooks in a subagent carry its `agent_id` but the main session's `transcript_path`. `claude_hook_session` finds the subagent's own transcript, `<session>/subagents/agent-<agent_id>.jsonl` beside the main one. The first hooks can run before that file exists, so report nothing rather than read the main session's
- Codex starts MCP servers with an empty env; forward variables through `env_vars` in its plugin manifest
- Codex runs its tools from inside a script, so a tool call doesn't say what ran. Take effects from the `CommandExecution` and `FileChange` items in `item_completed` events
- Codex gives the text it injects (AGENTS.md, skills, goals, notices of an aborted turn) the `user` role. Only `content_item_kinds` on the row tells it from a prompt: `user.text` and `user.image` are the prompt, and `user.goal` isn't. A prompt that a program sends through `codex exec` has the same kinds as a typed one
- Codex encrypts most messages between agents and most compaction summaries, so the archive holds only a message's header or the fact that it compacted
- Codex hooks report the root session's `session_id`, so take the thread ID from the rollout filename
- Claude Code writes one row per content block, and each repeats the whole message's ID and usage. Count a reply once, by its ID
- Claude Code records a prompt sent while the model works only as a `queued_command` attachment, and one that waits for the turn to end only as a `user` row
- `claude -p` gives its prompt no `origin`; `promptSource: "sdk"` marks it. As with `codex exec`, a prompt that a program sends this way is `Human` too
- Claude Code marks rows for tools run inside its `REPL` with the model `<synthetic>` and zero usage. Their edits are real; their usage isn't
- `agy` tool results carry no call ID. They take the steps right after the reply that made the calls, in order
- `agy` marks a tool's step `DONE`, `ERROR` or `INVALID` when it ends. A command it moves to the background gets one `RUNNING` row and no other, so its effects stay `Attempted`. How it ended is only in the text of a later `SYSTEM_MESSAGE`, which the parser doesn't read
- `agy` doesn't record the directory a command ran in, so a relative path that the shell writes to is left out of its trail unless the command first runs `cd` to an absolute path
- `agy` 1.6.3 saves an MCP result over 10,240 bytes to a file and gives the agent only its path. Codex 0.179.0 truncates one over 40,000 bytes, and Claude Code 2.1.357 saves one over 50,000 characters to a file. All three count the decoded text, not its JSON-RPC escapes
- `agy` records compaction as `type: "CHECKPOINT"` and has no compaction hook, so nothing is injected after it. Prefer `transcript_full.jsonl`, since `transcript.jsonl` truncates fields

## Harness tests

`crates/ctxctl/tests/harness` runs the real `claude`, `codex` and `agy` with the shipped plugin and an empty home. A local server plays the model from a script, so runs need no account and no network. CI runs them on every push and daily against the latest releases.

- Assert on what the model receives, not on ctxctl's own output
- Write a scenario once, against `Harness`, and list it for every harness that supports it
- When a harness changes how it records something, reproduce it here before changing a parser
- Read results in a later prompt than the calls that made them: Claude Code writes its transcript slightly behind the conversation
- Claude Code's `REPL` can't be turned on against the mock, so `claude_repl.jsonl` covers it

## Property tests

`tests/properties.rs` in `ctxctl-domain` and `ctxctl-store` use `proptest` to check rules that hold for any input: a planted secret never gets out, a session read as it grows matches one read at the end, a reply counts once, and pages join up to the whole event.

- When a secret can be written a new way, add it to `tests/support/planted_secret.rs`. Both crates use it
- Turn a failure's shrunk input into a plain example test with the fix, and commit the `.proptest-regressions` file it leaves
- After changing the redactor, search harder: `PROPTEST_CASES` doesn't override a test's own `cases`, so raise that number for one release-mode run

## Evals

- Commit the pass/fail gates before running a held-out set, and use that set once. Fix bugs against `dev`
- Enforce `ReadCutoff::At(t_cut)` on every retrieval path, so a replay can't read its own future
- Give intervals from the session-cluster bootstrap, and state the sample size when it's small
- A coding benchmark only tests recall if its sessions compact. Check the compaction count before drawing a conclusion
- The corpus and raw results contain private transcripts. They stay in `$XDG_STATE_HOME/ctxctl/eval-corpus/`, never in git

## Commands

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p ctxctl --test harness -- --ignored   # needs claude, codex and agy installed
cargo run -p xtask -- plugins --check
cargo run --release -p xtask -- compare <old ctxctl>   # needs local transcripts
```

## Releasing

1. Compare the last release with this checkout: `cargo run --release -p xtask -- compare <old ctxctl>`. It indexes every local transcript with both, prints each kind of difference with the private text masked, and fails when an archive would change but no version was raised. Every difference needs a reason
2. Bump `version` in the workspace `Cargo.toml` and the pin in `README.md`, then run `cargo run -p xtask -- plugins`
3. Commit as `Release vX.Y.Z`, tag it, and push both
4. Once the `CI` and `Harness tests` workflows pass on that commit, run `scripts/release-binaries`

## Issue tracking

Track work in beads (`bd`, prefix `ctxctl`), not in markdown TODO lists. `bd ready` lists open work, `bd update <id> --claim` takes an issue, and `bd close <id>` finishes it. `bd prime` prints the full workflow.

This repository is public and issues stay local: don't add a Dolt remote or run `bd dolt push` without the owner's approval.
