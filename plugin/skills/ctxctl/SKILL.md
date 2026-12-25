---
name: ctxctl
description: Inspect context usage, search earlier or compacted turns, and read archived events in this session.
---

# ctxctl

Use these read-only archive tools to inspect session context or recover exact details dropped by compaction:
- `context_inspect`: view last observed context usage, compaction count, and by `detail` the heaviest events (`"largest"`), the session's events in order from its first (`"turns"`), the rows that ctxctl couldn't read (`"summary"`), or the session's Artifact Trail + shared Workspace Snapshot (`"trail"`). `trail_omitted` counts the earlier entries that a long trail leaves out; find them with `context_search`
- `context_search`: search earlier or compacted events (`mode: "literal"`, the default, for exact paths/ticket keys/SHAs, `"fts"` for keywords). `hits_omitted` counts hits that didn't fit; narrow the query to see them
- `context_read`: retrieve a slice of any archived event by `event_seq`. A page can be shorter than `max_chars`; pass its `next_cursor` as `cursor` to read on

Earlier turns remain searchable after compaction — look up exact paths, identifiers, decisions, or tool outputs instead of guessing.
