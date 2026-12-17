---
name: ctxctl
description: Inspect context usage, search earlier or compacted turns, and read archived events in this Claude Code session.
---

# ctxctl

A factual `[ctx]` meter shows your last observed turn count, context size, cumulative tokens, cache read rate, and estimated API-equivalent cost.

You have three read-only archive tools for this session:
- `context_inspect`: view context usage, compaction count, heaviest events, or your session Artifact Trail + shared Workspace Snapshot
- `context_search`: search earlier or compacted events (`mode: "literal"` for exact paths/SHAs/identifiers, `mode: "fts"` for keywords)
- `context_read`: retrieve a paginated slice of any archived event by `event_seq`

Earlier turns remain searchable after compaction — look up exact paths, decisions, or outputs instead of guessing.
