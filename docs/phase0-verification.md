# Phase 0 Ground-Truth Verification

Captured on 2026-12-16 against locally installed CLIs:
- `claude`: `2.1.348`
- `codex`: `0.178.0`
- `agy`: `1.5.32`

## 1. Live MCP `tools/call` `_meta` Binding (All 3 Confirmed)

| Harness | Live `_meta` binding keys | Env inheritance | Binding strategy |
|---|---|---|---|
| **Claude (`2.1.348`)** | `_meta["claudecode/toolUseId"]` (`"toolu_..."`) | Inherits session env (`CLAUDE_CODE_SESSION_ID`, etc.) | `PreToolUse` records `tool_use_id -> (session_id, agent_id, transcript_path)` in `registry.db`; MCP joins on `_meta["claudecode/toolUseId"]` |
| **Codex (`0.178.0`)** | `_meta["threadId"]`, `_meta["sessionId"]`, `_meta["callId"]`, `_meta["x-codex-turn-metadata"]` (`thread_id`, `turn_id`, `model`, `reasoning_effort`) | **Bare env (`[]`)** | Bind directly on `_meta["threadId"]`; forward `CTXCTL_STATE_DIR` / `XDG_STATE_HOME` / `CODEX_HOME` via `.codex-plugin/plugin.json` `env_vars` |
| **`agy` (`1.5.32`)** | `_meta["antigravity.google/conversation_id"]`, `_meta["antigravity.google/root_conversation_id"]`, `_meta["antigravity.google/artifacts_dir"]` | Inherits `ANTIGRAVITY_*` env | Bind directly on `_meta["antigravity.google/conversation_id"]`; resolve transcript directly from `<artifacts_dir>/.system_generated/logs/transcript_full.jsonl` (fallback `transcript.jsonl`) |

No fallback to `cwd`, recency, or process-level env is needed on any of the three harnesses.

## 2. Transcript Schemas & Token Accounting (Verified)

### Claude Code (`~/.claude/projects/<slug>/<session_id>.jsonl`)
- **Conversation records**: `type: "user" | "assistant" | "system"`
- **Non-conversation bookkeeping records to skip**: `data-flow-records`, `api-request-blob`, `api-request`, `attachment`, `queue-operation`, `last-prompt`, `session-owner`, `atis-latch`, `bridge-session`, `mode`
- **Human provenance**: `origin.kind` values observed: `"human"`, `"peer"`, `"task-notification"`. Only `origin.kind == "human"` becomes `Provenance::Human`
- **Compaction boundary**: `type: "system"`, `subtype: "compact_boundary"` (with `compactMetadata`), followed by `type: "user"`, `isCompactSummary: true`
- **Token accounting**: additive — `context_tokens = input_tokens + cache_creation_input_tokens + cache_read_input_tokens`

### Codex (`~/.codex/sessions/YYYY/MM/DD/rollout-...-<thread_id>.jsonl`)
- **Conversation records**: `type: "response_item"` with `payload.type` in `message`, `function_call`, `function_call_output`, `custom_tool_call`, `custom_tool_call_output`, `reasoning`, `agent_message`; `type: "session_meta"`; `type: "turn_context"`
- **Compaction boundary**: `type: "compacted"` with `payload` carrying `window_number`, `window_id`, `previous_window_id`, `message`, `replacement_history`, `latest_token_usage_record`
- **Token accounting**: `type: "event_msg"`, `payload.type: "token_count"` with `payload.info.{last_token_usage, total_token_usage, model_context_window, last_usage_includes_reasoning}`; `input_tokens` already includes cached tokens

### Antigravity `agy` (`<artifacts_dir>/.system_generated/logs/transcript_full.jsonl`)
- **Record types**: `USER_INPUT` (`source: "USER_EXPLICIT"`), `PLANNER_RESPONSE` (`source: "MODEL"`), `GENERIC` (`source: "MODEL"`), `SYSTEM_MESSAGE` (`source: "SYSTEM"`), keyed by monotonic `step_index`
- **Truncation**: compact `transcript.jsonl` records `truncated_fields`; prefer `transcript_full.jsonl` when present
- **Token accounting (empirically proved additive)**:
  - Observed consecutive `PLANNER_RESPONSE` rows:
    - `(input_tokens=17156, cache_read_tokens=26950)` → sum `44,106`
    - `(input_tokens=2208, cache_read_tokens=42057)` → sum `44,265`
    - `(input_tokens=2843, cache_read_tokens=52832)` → sum `55,675`
    - `(input_tokens=3961, cache_read_tokens=55673)` → sum `59,634`
  - `input_tokens` is uncached input; therefore **`context_tokens = input_tokens + cache_read_tokens`**
