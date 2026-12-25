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
- **Non-conversation bookkeeping records to skip**: `data-flow-records`, `api-request-blob`, `api-request`, `queue-operation`, `last-prompt`, `session-owner`, `atis-latch`, `bridge-session`, `mode` and more. Each parser's `BOOKKEEPING` lists have them all
- **Attachments**: `type: "attachment"` with `attachment.type: "queued_command"` holds a prompt sent while the model was working. `attachment.prompt` is a string or a list of `text` blocks, `attachment.origin.kind` names its sender, and the row's `rendered` is the wrapped copy that the model received. The prompt gets no `user` row. One that waits for the turn to end gets a `user` row with `promptSource: "queued"` and no attachment
- **Human provenance**: `origin.kind` values observed: `"human"`, `"peer"`, `"coordinator"`, `"task-notification"`, `"auto-continuation"`, `"unclassified"`. `"human"` becomes `Provenance::Human`. `claude -p` records no origin, so a row without one is `Human` when its `promptSource` is `"sdk"` or `"typed"`. In 2.1.357, Stop hook feedback has no `promptSource`, and a message the host marks `isSynthetic` has `"system"`. A prompt queued through `--input-format stream-json` has neither field and stays `Unattributed`
- **Compaction boundary**: `type: "system"`, `subtype: "compact_boundary"` (with `compactMetadata`), followed by `type: "user"`, `isCompactSummary: true`
- **Token accounting**: additive — `context_tokens = input_tokens + cache_creation_input_tokens + cache_read_input_tokens`

### Codex (`~/.codex/sessions/YYYY/MM/DD/rollout-...-<thread_id>.jsonl`)
- **Conversation records**: `type: "response_item"` with `payload.type` in `message`, `function_call`, `function_call_output`, `custom_tool_call`, `custom_tool_call_output`, `reasoning`, `agent_message`; `type: "session_meta"`; `type: "turn_context"`
- **Human provenance**: a `message` with `role: "user"` names each part of its content in `internal_chat_message_metadata_passthrough.content_item_kinds`. Captured on 2026-12-23 with `codex` `0.179.0`, and in local rollouts:
  - Prompt: `user.text`, and `user.image` for an attached image, whose `<image>` tags are `user.text` parts
  - Injected: `agents_md.instructions`, `environments.environment_context`, `skills.selected_skill_instructions`, `goal.internal_context`, `user.goal`, `generic.turn_aborted`
  - Rows from `0.149.0` and earlier have no kinds
- **Hook output**: `role: "developer"` with the kind `hooks.additional_context`
- **Messages between agents**: `agent_message` with `author`, `recipient` and `content`, which has an `input_text` header and often an `encrypted_content` payload. In all 242 local rows the author is another agent
- **Compaction boundary**: `type: "compacted"` with `payload` carrying `window_number`, `window_id`, `previous_window_id`, `message`, `replacement_history`, `latest_token_usage_record`. `message` is empty when the summary is encrypted, as in 40 of 45 local rows
- **Token accounting**: `type: "event_msg"`, `payload.type: "token_count"` with `payload.info.{last_token_usage, total_token_usage, model_context_window, last_usage_includes_reasoning}`; `input_tokens` already includes cached tokens
- **No rollout**: `codex exec --ephemeral` saves none, and its hooks get `transcript_path: null`. Captured on 2026-12-23 with `codex` `0.179.0`

### Antigravity `agy` (`<artifacts_dir>/.system_generated/logs/transcript_full.jsonl`)
- **Record types**: `USER_INPUT` (`source: "USER_EXPLICIT"`), `PLANNER_RESPONSE` (`source: "MODEL"`), `GENERIC` (`source: "MODEL"`), `SYSTEM_MESSAGE` (`source: "SYSTEM"`), `ERROR_MESSAGE` (`source: "SYSTEM"`, what `agy` tells the model when a reply fails, with the same text in `error`), keyed by monotonic `step_index`
- **Truncation**: compact `transcript.jsonl` records `truncated_fields`; prefer `transcript_full.jsonl` when present
- **Token accounting (empirically proved additive)**:
  - Observed consecutive `PLANNER_RESPONSE` rows:
    - `(input_tokens=17156, cache_read_tokens=26950)` → sum `44,106`
    - `(input_tokens=2208, cache_read_tokens=42057)` → sum `44,265`
    - `(input_tokens=2843, cache_read_tokens=52832)` → sum `55,675`
    - `(input_tokens=3961, cache_read_tokens=55673)` → sum `59,634`
  - `input_tokens` is uncached input; therefore **`context_tokens = input_tokens + cache_read_tokens`**

## 3. Compaction Limits (Not Reported by Any Harness)

Captured on 2026-12-23 with an empty home and a scripted model, against `claude` `2.1.357`, `codex` `0.179.0` and `agy` `1.6.3`. Each session ran with a distinctive limit, and the transcript, hook stdin, hook and MCP server env, and MCP `_meta` were searched for it.

| Harness | Limit set with | Where it appears | What is reported instead |
|---|---|---|---|
| **Claude** | `--autocompact 300k` | Nowhere | `context_window.context_window_size` on `PreToolUse` and `PostToolBatch` is the model's window (`1000000`) |
| **Claude** | `env` in `settings.json` | Hook and MCP server env | |
| **Codex** | `-c model_auto_compact_token_limit=77777` | Nowhere, including `turn_context`, `thread_settings_applied` and the SQLite files in `$CODEX_HOME` | `model_context_window` in `task_started` and `token_count` is 95% of the model's window (`475000` of `500000`) |
| **Codex** | `--profile small` | Nowhere, and neither does the profile's name | |
| **`agy`** | `AGY_CLI_AUTO_COMPACT_OVERRIDE=77777` | Hook and MCP server env | |

### The window that Claude Code reports

Captured on 2026-12-24 with an empty home and a scripted model, against `claude` `2.1.358`. `PreToolUse` and `PostToolBatch` give `model` and `context_window.context_window_size`. `UserPromptSubmit`, `SessionStart`, `SubagentStart` and `PreCompact` give no window.

| Session | `model` | `context_window_size` |
|---|---|---|
| Main | `claude-opus-5-6` | `1000000` |
| Resumed with `--model claude-haiku-4-5` | `claude-haiku-4-5` | `200000` |
| Resumed with `--model claude-sonnet-4-5[1m]` | `claude-sonnet-4-5[1m]` | `1000000` |
| Subagent on Haiku 4.5, in a main session on Opus 5.6 | `claude-haiku-4-5` | `200000` |
| Subagent on Opus 5.6, in a main session on Haiku 4.5 | `claude-opus-5-6` | `1000000` |
| A model that Claude Code doesn't know | `local-llama` | `1000000` |
| The same, with `CLAUDE_CODE_MAX_CONTEXT_TOKENS=262144` | `local-llama` | `262144` |

A resumed session keeps its own model when only the settings name another.

### Which setting wins

**Claude Code**: read from `effectiveWindow` in `--debug-file` output, which is the limit less 20,000.
- `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, then `--autocompact`, then the highest settings file that sets a window for the model or for every model. Within a file, `modelSettings.<model>.autoCompactWindow` wins
- A project's `autoCompactWindow` overrides the user's `modelSettings` entry, and `"auto"` in a project overrides a number in the user's file
- Below 100,000, a settings file's value is skipped and the variable's is raised to 100,000
- `modelSettings` keys match with or without `[1m]`
- `.claude/settings.json` comes from `CLAUDE_PROJECT_DIR`, the directory that Claude Code started in. `.claude/settings.local.json` comes from the root of the repository, and for a worktree from the main checkout, even if the worktree has its own
- `autoCompactEnabled: false` or `DISABLE_AUTO_COMPACT=1` turns the limit off
- With nothing set, `claude-opus-5-6` had a limit of 400,000, and more once a session was resumed above that

**Codex**: read from whether a session at 120,000 tokens compacted on its next prompt.
- `-c`, then a trusted project's `.codex/config.toml`, then `$CODEX_HOME/config.toml`. An untrusted project's file is ignored
- With nothing set, `gpt-6.2-sol` compacted at 460,000 tokens and not at 440,000. The source puts the default at 90% of the full window

## 4. Hooks in a Claude Code Subagent

Captured on 2026-12-23 with an empty home and a scripted model, against `claude` `2.1.357`. The payloads are in `tests/fixtures/claude_subagent_hooks.jsonl`.

- `PreToolUse`, `PostToolBatch`, `PreCompact` and `SessionStart` (`source: "compact"`) fire in a subagent with its `agent_id`. Their `session_id` and `transcript_path` are the main session's
- Only `SubagentStop` names the subagent's own transcript, as `agent_transcript_path`. It is `<session_id>/subagents/agent-<agent_id>.jsonl`, in the directory that holds the main transcript. A subagent started by another subagent has its file in the same place
- The file was missing at some subagents' first `PreToolUse`, and there by the `PostToolBatch` that followed
- The agent that writes a compaction summary has an `agent_id` too, but no transcript file ever appeared for it
