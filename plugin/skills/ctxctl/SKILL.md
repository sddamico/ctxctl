---
name: ctxctl
description: Inspect context usage, search earlier or compacted turns, and read archived events in this session.
---

# ctxctl

Use these read-only archive tools to inspect session context or recover exact details dropped by compaction:
- `context_inspect`: view last observed context usage, compaction count, heaviest events (`detail: "largest"` | `"turns"` | `"summary"`), or the confirmed session Artifact Trail + shared Workspace Snapshot (`detail: "trail"`). `trail_omitted` counts the earlier entries that a long trail leaves out; find them with `context_search`
- `context_search`: search earlier or compacted events (`mode: "literal"` for exact paths/ticket keys/SHAs, `mode: "fts"` for keywords)
- `context_read`: retrieve a cursor-paginated slice of any archived event by `event_seq`

Earlier turns remain searchable after compaction — look up exact paths, identifiers, decisions, or tool outputs instead of guessing.
