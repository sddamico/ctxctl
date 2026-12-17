---
name: ctxctl
description: Inspect context usage, search earlier or compacted steps, and read archived events in this Antigravity conversation.
---

# ctxctl

You have three read-only archive tools for this conversation:
- `context_inspect`: view last observed token usage, heaviest steps, or your conversation Artifact Trail
- `context_search`: search earlier or compacted steps (`mode: "literal"` for exact paths/SHAs/identifiers, `mode: "fts"` for keywords)
- `context_read`: retrieve a paginated slice of any archived step by `event_seq`

Earlier steps remain searchable in `transcript_full.jsonl` even after `/compact` or auto-compaction — look up exact paths, decisions, or outputs instead of guessing.
