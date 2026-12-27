# Glossary

**Frontend**: `crates/ctxctl`, which turns CLI, MCP and hook input into calls to the backend, and results into text, JSON and exit codes.

**Backend**: `ctxctl-app` and the crates below it. `CtxApp`'s use cases are the only way in.

**Session**: one live conversation stream in a harness, identified by a `SessionKey` (`(session_id, optional agent_id)` on Claude Code, `thread_id` on Codex, `conversation_id` on Antigravity `agy`). Subagents are distinct sessions, each with its own transcript and archive database.

**Bound Session**: a `SessionKey` with the transcript that is that session's own, a `ReadCutoff`, and its reader, the harness that shows the results to its model. `ctxctl-app` makes one from what a harness says about a tool call (`CallIdentity`) or a hook (`HookIdentity`), and an archive is read only through one. Each use case uses one up.

**Pinned Session**: a session named when `ctxctl mcp` starts, which then answers every call from it. Only `ctxctl-eval` and `xtask compare` pin one.

**Transcript**: the JSONL rows that a harness writes about one session. They are in one file, except in a Codex session that the user rewound: it has a rollout from the start and another from each rewind on. The Blood build reads those as one transcript, the oldest first, so what was said before a rewind stays in the archive.

**Local Transcript**: a transcript that a harness keeps on this machine, with its `SessionKey`, whether or not `ctxctl` has indexed it. `xtask compare` indexes them all, and the eval's corpus scan looks among them for sessions that compacted.

**Event**: one thing that was said or done in a session, from one row of its transcript. The parser makes a `ParsedEvent` with its `Provenance`, `EventPayload` and `ToolEffect`s, and the archive numbers them in order from 1 (`EventSeq`). Its text stays in the transcript.

**Parse Outcome**: what a parser made of one transcript row: an event with its `Facts`, only `Facts` (the model, usage, context window or how a tool call ended), `Bookkeeping` that the parser leaves out on purpose, or `Unrecognized`, a type of row that it doesn't know.

**Provenance**: where an event came from: `Human`, `Assistant`, `ToolResult`, `System`, `Reminder`, `HookInjected`, `CompactSummary`, `Peer`, or `Unattributed`. Only an explicit human origin (`origin.kind: "human"` on Claude Code, or `promptSource: "sdk"` or `"typed"` on a row with no origin; only `user.text` and `user.image` in `content_item_kinds` on Codex; `source: "USER_EXPLICIT"` on `agy`) becomes `Human`, and only `Human` is quoted as a user instruction. `Peer` is a message from another agent, and `Unattributed` is a row that doesn't say where it came from.

**Tool Effect**: a harness-neutral workspace action extracted from a tool call and its correlated result (`Read`, `Edit`, `Create`, `Exec`), marked `Attempted` or `Confirmed`. A shell command is an `Exec`, plus an `Edit` for each file its text shows it writing. It never claims a `Create`, because `>` can replace a file, and a file that takes a command's errors along with its output is a log, so it doesn't count. Harness tool schemas stop inside `ctxctl-transcript`.

**Artifact Trail**: the pure session-scoped fold of this session's `ToolEffect`s up to a `ReadCutoff`, one entry per changed file, read file or command, with the one touched last at the end. A trail that is capped lists file changes first, then reads, then commands, each still in that order, and `TrailOmitted` counts the earliest of each that were left out. Never merged with working-tree-global git state.

**Workspace Snapshot**: a timestamped git observation of a working tree (`Clean`, `Dirty`, `Detached`, `OperationInProgress`, `NotARepo`, `Unavailable`), labeled as shared checkout state and never attributed to one session. `Unavailable` says why git couldn't answer, and `Dirty` counts every changed path but lists only the first 50. Captured at `SessionStart` on Claude Code and Codex, and at `PreCompact` on Claude Code.

**Archive**: `registry.db` (sessions, per-call bindings, workspace snapshots) plus a file per session in `sessions/` (`0600`) holding contentless word + trigram FTS5 indexes over `RedactedText` and the place where the last ingest stopped. The file's name has the versions of the schema, the parser and the redactor that made it, and a build of `ctxctl` reads only its own. `SessionArchive` is one session's file, opened once for all that a call reads from it.

**Redacted Text**: an event's text after a `Redactor` has hidden its secrets, the same way each time. Raw unredacted transcript text never leaves `ctxctl-store`; indexing, literal confirmation, previews, reads, and checkpoint quotes all consume `RedactedText` with unified redacted-character offsets and cursors. The name of a tool, a model or a media type is a `RedactedName`, which a model gets without a frame.

**Framed Text**: `RedactedText` in the `<archived-transcript-excerpt untrusted="true">` tags that tell a model not to take it as instructions, with any such tag inside it escaped. `Framed` in `crates/ctxctl` is the only maker.

**Ingest Outcome**: what one ingest of a transcript did: how many events it added, whether the harness was still writing the last row, whether it ran out of time (in the Blood build, where a hook has a deadline), and the `RebuildReason` if it indexed the session again from the start. That is `OlderArchive`, `TranscriptReplaced` (another file, or a shorter one) or `TranscriptRewritten` (the digest of the indexed rows changed).

**Skipped Rows**: how many rows of a transcript the archive has nothing of, though they may hold something: those of a type that the parser doesn't know, counted by type, and those that aren't JSON objects. `context_inspect`'s summary and `ctxctl inspect` show them.

**Read Cutoff**: `ReadCutoff::Live` or `ReadCutoff::At(EventSeq)`, given when an archive is opened, so that a replay can't read past `t_cut`. The archive then answers as it would have just before the next event: with the model, usage, cost and confirmed effects of that moment. What a row without an event says, such as a token count, belongs to the event before it.

**Session History**: every event of a session up to a `ReadCutoff`, with its human quotes, trail and compaction count. `CtxApp::history` gives it, and refuses one with an event that can't be read back. Only `ctxctl-eval` asks for one.

**Compaction Generation**: the transcript-derived count of compaction boundaries observed in a session.

**Usage Snapshot**: normalized per-harness token accounting (`context_tokens`, `input_tokens`, `cache_read_tokens`, `cache_write_tokens`, `output_tokens`). Claude Code is additive (`input + cache_creation + cache_read`), and so is `agy` (`input + cache_read`). Codex `input_tokens` already includes cached tokens.

**Turn**: one model reply, however many transcript rows report it. The meter counts turns and adds up their usage for each model (`SessionUsage`). `context_inspect`'s `detail: "turns"` lists events, not turns: a session's first ones, in order.

**Meter**: the one-line `[ctx]` telemetry emitted at most once per turn through each harness's hook: `PostToolBatch` and `UserPromptSubmit` on Claude Code, `UserPromptSubmit` on Codex, and `PreInvocation` at `invocationNum == 0` on `agy` (`CTXCTL_AGY_METER=0` turns it off). It states facts and never advises compacting.

**Post-Compaction Message**: what a hook tells the model after its harness compacts a session: the `ArtifactTrail` and `WorkspaceSnapshot` (`PostCompactContext`), and a pointer to the archive.

**Context Window**: the most tokens a model accepts, read from the transcript, from what the harness reports to a hook (`ReportedWindow`) or from the `ModelCatalog`, in that order. For a Claude Code model that none of them knows, it is `CLAUDE_CODE_MAX_CONTEXT_TOKENS`.

**Reported Window**: the window that Claude Code gives its `PreToolUse` and `PostToolBatch` hooks, with the name of the model in use. It counts for that call or batch, and after it for as long as the replies come from that model.

**Compaction Limit**: how full a session gets before its harness compacts it, as set by the user in that harness (`ContextLimits`), with the name of the variable or file that sets it. The meter and `context_inspect` measure against this if it is below the context window, and against the window otherwise.

**Context Usage**: a session's context window, compaction limit and estimated cost. Each reply costs what its own model charges, and there is no estimate if any reply came from a model without a known price. `ctxctl-app` works it out once, for both the meter and `context_inspect`.

**Checkpoint**: a self-contained replacement for a session's history (handoff, `ArtifactTrail`, `Human` quotes and an archive pointer, at most 40,000 characters), compiled by `build_checkpoint`. Only the `clear-*` arms of `ctxctl-eval` use it; `ctxctl` never replaces a live session's history.

**Replay Window**: a frozen pre-compaction history cut off strictly at `t_cut` for Tier 1 memory-retention evaluation. It records the versions that made it (`MadeBy`: ctxctl, schema, parser and redactor), and only a build with the same ones can run it. A compaction whose native summary is missing or encrypted gives no window.

**Probe**: a ground-truth question derived strictly from events before `t_cut`, evaluated in an isolated single-turn conversation with `ReadCutoff::At(t_cut)` enforced on every retrieval path.

**Probe Set**: the windows that `ctxctl-eval replay extract` saves for one split, in which no two probes have the same question and answer. `extract` also names the sessions in it that share over 20% of their events, because their scores aren't independent.

**Probe Outcome**: what became of a probe in one arm: `Scored`, or `Failed` with a `ProbeFailure` that says why. A failed probe has no score, which differs from a score of 0.

**Scored Pair**: a probe that both arms of a comparison scored. All of a stage's figures come from its scored pairs.

**Replay Arm**: one of the four setups compared on every probe: `native-compact`, `native+lookup`, `clear-no-lookup` and `clear+lookup`.

**Finding**: one thing that `ctxctl doctor` found about the archive's permissions, a harness or its plugin, with a `Severity`. A check that can't be made is a `Finding` too. Doctor exits 1 if one is a `Fail`.

**Stage 1 / Stage 2**: names the evals use for the two designs they compared. Stage 1 is native compaction plus archive lookup, which is what `ctxctl` ships. Stage 2 replaced compaction with a full reset through a proxy (`claude-ctx`, `clear_context`); it failed its gate and was not built.
