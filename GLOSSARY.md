# Glossary

**Session**: one live conversation stream in a harness, identified by a `SessionKey` (`(session_id, optional agent_id)` on Claude Code, `thread_id` on Codex, `conversation_id` on Antigravity `agy`). Subagents are distinct sessions with isolated archive databases.

**Mode**: the operating mode of `ctxctl` — `ProxyFree` (Stage 1: in-place transcript indexing, lookup tools, pure session trail, hooks) or `ResetProxy` (Stage 2, eval-gated: opt-in `claude-ctx` wrapper running a cloud-only stateless full-reset proxy). "Tier" refers exclusively to evaluations (`Tier 0a/0b/1/2`).

**Source Event**: an immutable, ordered record (`EventSeq(u64)`) parsed from a harness transcript carrying `Provenance`, `EventPayload`, and optional normalized `ToolEffect`s.

**Provenance**: where a `SourceEvent` came from — `Human`, `Assistant`, `ToolResult`, `System`, `Reminder`, `HookInjected`, `CompactSummary`, `Checkpoint`, `Peer`, or `Unattributed`. Only an explicit human origin (such as `origin.kind: "human"` on Claude Code) becomes `Human`, and only `Human` is quoted as a user instruction.

**Tool Effect**: a harness-neutral workspace action extracted from a tool call and its correlated result (`Read`, `Edit`, `Create`, `Exec`), marked `Attempted` or `Confirmed`. Harness tool schemas stop inside `ctxctl-transcript`.

**Artifact Trail**: the pure session-scoped fold of this session's `ToolEffect`s up to a `ReadCutoff`. Never merged with working-tree-global git state.

**Workspace Snapshot**: a timestamped git observation of a working tree (`Clean`, `Dirty`, `Detached`, `OperationInProgress`, `NotARepo`, `Unavailable`), explicitly labeled as shared checkout state not attributed to a single session, captured at `SessionStart` and `PreCompact`.

**Archive**: `registry.db` (sessions, per-call bindings, workspace snapshots) plus per-session `sessions/<key>.db` (`0600`) holding contentless word + trigram FTS5 indexes over `RedactedText` and `IngestState` metadata.

**Redacted Text**: canonical text emitted by `SourceReader` after deterministic secret redaction. Raw unredacted transcript text never leaves `ctxctl-store`; indexing, literal confirmation, previews, reads, and checkpoint quotes all consume `RedactedText` with unified redacted-character offsets and cursors.

**Ingest State**: the incremental ingestion state of a transcript file — `Synced`, `PartialLine`, `RotatedOrTruncated`, or `Forked`, verified by file identity, length, and pre-offset digest.

**Read Cutoff**: `ReadCutoff::Live` or `ReadCutoff::At(EventSeq)`, enforced on every archive query so Tier 1 replay can never read past `t_cut`.

**Compaction Generation**: the transcript-derived count of compaction boundaries observed in a session.

**Usage Snapshot**: normalized per-harness token accounting (`context_tokens`, `input_tokens`, `cache_read_tokens`, `cache_write_tokens`, `output_tokens`). Claude Code is additive (`input + cache_creation + cache_read`); Codex `input_tokens` already includes cached tokens; `agy` is verified empirically in Phase 0.

**Meter**: the 1-line factual telemetry line emitted through each harness's supported channel (`PostToolBatch` + `UserPromptSubmit` on Claude Code, `UserPromptSubmit` on Codex, off by default / opt-in `PreInvocation` at `invocationNum == 0` on `agy`).

**Checkpoint** *(Stage 2)*: the self-contained replacement payload compiled by `clear_context` MCP (`handoff` + cumulative `ArtifactTrail` + cumulative `Human` quotes + `cite_ids` + archive lookup footer, hard-capped at ≤ 40,000 characters) and returned as `Committed { schema, checkpoint, archive_range }` or `Rejected(CheckpointError)`.

**Projection** *(Stage 2)*: the outbound `messages[]` array produced by pure `project()` from incoming `messages[]` alone, preserving leading `CLAUDE.md` reminder blocks and pre-reset `role: "system"` turns and enforcing ≤ 4 `cache_control` breakpoints.

**Replay Window**: a frozen pre-compaction history cut off strictly at `t_cut` for Tier 1 memory-retention evaluation.

**Probe**: a ground-truth question derived strictly from events before `t_cut`, evaluated in an isolated single-turn conversation with `ReadCutoff::At(t_cut)` enforced on every retrieval path.
