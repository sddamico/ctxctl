use std::path::Path;

use ctxctl_domain::{EffectStatus, NO_READABLE_SUMMARY, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::{Map, Value};

use crate::shell::command_effects;
use crate::{Facts, ParseOutcome, ParsedEvent, type_of};

/// Types of row that are left out. One that is in none of these lists is `Unrecognized`.
const BOOKKEEPING: &[&str] = &[
    "inter_agent_communication_metadata",
    "session_meta",
    "token_usage_record",
    "world_state",
];

const BOOKKEEPING_EVENTS: &[&str] = &[
    "agent_message",
    "agent_reasoning",
    "context_compacted",
    "entered_review_mode",
    "exited_review_mode",
    "patch_apply_end",
    "task_complete",
    "task_started",
    "thread_goal_updated",
    "thread_rolled_back",
    "thread_settings_applied",
    "turn_aborted",
    "user_message",
    "web_search_end",
];

const BOOKKEEPING_COMPLETED_ITEMS: &[&str] = &[
    "AgentMessage",
    "CollabAgentToolCall",
    "ContextCompaction",
    "Extension",
    "ImageView",
    "McpToolCall",
    "Reasoning",
    "SubAgentActivity",
    "UserMessage",
];

const BOOKKEEPING_RESPONSE_ITEMS: &[&str] = &["additional_tools", "configuration_update", "reasoning"];

/// The thread ID in a rollout's name, `rollout-<timestamp>-<uuid>.jsonl`. After a rewind Codex goes on in a new
/// rollout, `rollout-<timestamp>-<uuid>_<another>.jsonl`.
pub fn codex_thread_id(rollout: &Path) -> Option<String> {
    let name = rollout.file_stem()?.to_str()?;
    let segments: Vec<&str> = name.split('_').next()?.split('-').collect();
    let uuid = segments.get(segments.len().checked_sub(5)?..)?.join("-");
    (uuid.len() == 36 && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(uuid)
}

/// The ID that Codex gave a rollout after a rewind. It sorts them by age, because it starts with the time in UTC, and
/// the time in the name is local. A thread's first rollout has none.
pub fn codex_rewind_id(rollout: &Path) -> Option<&str> {
    Some(rollout.file_stem()?.to_str()?.split_once('_')?.1)
}

/// The directory in a rollout's first row, which describes its session. It isn't redacted.
pub fn codex_session_cwd(first_row: &str) -> Option<String> {
    let row: Value = serde_json::from_str(first_row).ok()?;
    Some(row.pointer("/payload/cwd")?.as_str()?.to_string())
}

pub(crate) fn parse_row(row: &Map<String, Value>) -> ParseOutcome {
    let payload = row.get("payload").and_then(Value::as_object);
    match type_of(row) {
        "compacted" => {
            let summary = payload
                .and_then(|p| p.get("message")?.as_str())
                // Empty when Codex keeps the summary encrypted.
                .filter(|m| !m.trim().is_empty())
                .unwrap_or(NO_READABLE_SUMMARY);
            let event = ParsedEvent {
                is_compaction_boundary: true,
                ..ParsedEvent::new(Provenance::CompactSummary, summary.to_string())
            };
            ParseOutcome::Event(event, Facts::default())
        }
        "turn_context" => {
            let model = payload.and_then(|p| p.get("model")?.as_str());
            ParseOutcome::from(Facts {
                model: model.map(str::to_string),
                ..Facts::default()
            })
        }
        "event_msg" => parse_event_msg(payload),
        "response_item" => parse_response_item(payload),
        kind if BOOKKEEPING.contains(&kind) => ParseOutcome::Bookkeeping,
        kind => ParseOutcome::unrecognized(&[kind]),
    }
}

fn parse_event_msg(payload: Option<&Map<String, Value>>) -> ParseOutcome {
    match (payload.map_or("", type_of), payload) {
        ("token_count", Some(count)) => parse_token_count(count),
        ("item_completed", Some(completed)) => parse_completed_item(completed.get("item")),
        (kind, _) if BOOKKEEPING_EVENTS.contains(&kind) => ParseOutcome::Bookkeeping,
        (kind, _) => ParseOutcome::unrecognized(&["event_msg", kind]),
    }
}

fn parse_token_count(count: &Map<String, Value>) -> ParseOutcome {
    let info = |field: &str| count.get("info")?.get(field);
    let last = |field: &str| info("last_token_usage")?.get(field)?.as_u64();
    let usage = UsageSnapshot::from_codex(
        last("input_tokens").unwrap_or(0),
        last("cached_input_tokens").unwrap_or(0),
        last("output_tokens").unwrap_or(0),
    );
    // After a compaction there is no reply yet, only an estimate of what is left.
    let has_reply = usage != UsageSnapshot::default();
    ParseOutcome::from(Facts {
        // Codex sometimes repeats a count. The session total only moves when the model replies.
        usage: info("total_token_usage").filter(|_| has_reply).map(|total| ReplyUsage {
            reply_id: total.to_string(),
            usage,
        }),
        context_tokens: last("total_tokens").filter(|_| !has_reply),
        context_window: info("model_context_window").and_then(Value::as_u64),
        ..Facts::default()
    })
}

/// Codex runs its tools from inside a script, so the call itself doesn't say what ran.
/// These records do: one per command and per patch, written when it finishes.
fn parse_completed_item(item: Option<&Value>) -> ParseOutcome {
    let field = |name: &str| item.and_then(|item| item.get(name)?.as_str());
    let status = if field("status") == Some("completed") {
        EffectStatus::Confirmed
    } else {
        EffectStatus::Attempted
    };
    let effects = match (field("type").unwrap_or(""), item) {
        ("FileChange", Some(item)) => file_change_effects(item, status),
        ("CommandExecution", Some(item)) => executed_effects(item, status),
        (kind, _) if BOOKKEEPING_COMPLETED_ITEMS.contains(&kind) => return ParseOutcome::Bookkeeping,
        (kind, _) => return ParseOutcome::unrecognized(&["event_msg", "item_completed", kind]),
    };
    let changed: Vec<&str> = effects.iter().filter_map(changed_path).collect();
    let text = changed.join("\n");
    let event = ParsedEvent {
        tool_effects: effects.into_iter().map(|effect| (None, effect)).collect(),
        ..ParsedEvent::new(Provenance::ToolResult, text)
    };
    ParseOutcome::new(event, Facts::default())
}

fn changed_path(effect: &ToolEffect) -> Option<&str> {
    match effect {
        ToolEffect::Create { path, .. } | ToolEffect::Edit { path, .. } => Some(path),
        ToolEffect::Read { .. } | ToolEffect::Exec { .. } => None,
    }
}

fn file_change_effects(item: &Value, status: EffectStatus) -> Vec<ToolEffect> {
    let Some(changes) = item.get("changes").and_then(Value::as_object) else {
        return Vec::new();
    };
    changes
        .iter()
        .map(|(path, change)| {
            let field = |name| change.get(name).and_then(Value::as_str);
            let path = field("move_path").unwrap_or(path).to_string();
            if field("type") == Some("add") {
                ToolEffect::Create { path, status }
            } else {
                ToolEffect::Edit { path, status }
            }
        })
        .collect()
}

/// Anything that isn't an escape stays as it is.
fn percent_decoded(encoded: &str) -> String {
    let mut parts = encoded.split('%');
    let mut decoded: Vec<u8> = parts.next().unwrap_or("").into();
    for part in parts {
        let escaped = part.get(..2).filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
        match escaped.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) => {
                decoded.push(byte);
                decoded.extend(part.bytes().skip(2));
            }
            None => {
                decoded.push(b'%');
                decoded.extend(part.bytes());
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn executed_effects(item: &Value, status: EffectStatus) -> Vec<ToolEffect> {
    let cwd = item.get("cwd").and_then(Value::as_str).unwrap_or("");
    let cwd = cwd
        .strip_prefix("file://")
        .map_or_else(|| cwd.to_string(), percent_decoded);
    let cwd = Path::new(&cwd);
    let read_path = |cmd: &Value| {
        let path = cmd.get("path").and_then(Value::as_str)?;
        (cmd.get("type").and_then(Value::as_str) == Some("read")).then(|| cwd.join(path).to_string_lossy().into_owned())
    };
    let reads: Option<Vec<String>> = item
        .get("parsed_cmd")
        .and_then(Value::as_array)
        .filter(|cmds| !cmds.is_empty())
        .and_then(|cmds| cmds.iter().map(read_path).collect());
    if let Some(paths) = reads {
        return paths
            .into_iter()
            .map(|path| ToolEffect::Read { path, status })
            .collect();
    }
    // `[shell, "-lc", script]`
    let script = item.pointer("/command/2").and_then(Value::as_str);
    script.map_or_else(Vec::new, |script| command_effects(script, Some(cwd), status))
}

fn content_text(item: &Map<String, Value>) -> String {
    let texts: Vec<&str> = match item.get("content") {
        Some(Value::Array(parts)) => parts.iter().filter_map(|part| part.get("text")?.as_str()).collect(),
        Some(Value::String(text)) => vec![text],
        _ => Vec::new(),
    };
    texts.join("\n")
}

/// What Codex says each part of a message is, such as `user.text` or `agents_md.instructions`.
/// Empty in rows from versions that didn't record it.
fn content_kinds(message: &Map<String, Value>) -> Vec<&str> {
    message
        .get("internal_chat_message_metadata_passthrough")
        .and_then(|metadata| metadata.get("content_item_kinds")?.as_array())
        .map_or_else(Vec::new, |kinds| kinds.iter().filter_map(Value::as_str).collect())
}

/// Codex gives its own instructions the `user` role too, so only the kinds tell a prompt from them.
fn message_provenance(role: &str, kinds: &[&str]) -> Provenance {
    match role {
        "user" if kinds.is_empty() => Provenance::Unattributed,
        // Not all of `user.*`: `user.goal` is a reminder that Codex writes.
        "user" if kinds.iter().all(|kind| matches!(*kind, "user.text" | "user.image")) => Provenance::Human,
        "user" => Provenance::Reminder,
        "assistant" => Provenance::Assistant,
        "system" | "developer" if kinds.contains(&"hooks.additional_context") => Provenance::HookInjected,
        "system" | "developer" => Provenance::System,
        _ => Provenance::Unattributed,
    }
}

fn parse_response_item(payload: Option<&Map<String, Value>>) -> ParseOutcome {
    let event = match (payload.map_or("", type_of), payload) {
        ("message", Some(message)) => {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            ParsedEvent::new(message_provenance(role, &content_kinds(message)), content_text(message))
        }
        // What another agent sent to this one. The part that it encrypts can't be archived.
        ("agent_message", Some(message)) => ParsedEvent::new(Provenance::Peer, content_text(message)),
        ("function_call" | "custom_tool_call", Some(call)) => {
            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
            let args = call.get("arguments").or_else(|| call.get("input"));
            let text = format!("[tool_call:{name}] {}", args.map(as_text).unwrap_or_default());
            ParsedEvent {
                tool_name: (!name.is_empty()).then(|| name.to_string()),
                ..ParsedEvent::new(Provenance::Assistant, text)
            }
        }
        ("function_call_output" | "custom_tool_call_output", Some(result)) => {
            let output = result.get("output").map(as_text).unwrap_or_default();
            ParsedEvent::new(Provenance::ToolResult, output)
        }
        (kind, _) if BOOKKEEPING_RESPONSE_ITEMS.contains(&kind) => return ParseOutcome::Bookkeeping,
        (kind, _) => return ParseOutcome::unrecognized(&["response_item", kind]),
    };
    ParseOutcome::new(event, Facts::default())
}

/// A string's own text, and any other value as JSON.
fn as_text(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_string)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(row: &Value) -> ParsedEvent {
        let ParseOutcome::Event(event, _) = parse_row(row.as_object().unwrap()) else {
            panic!("{row} is no event");
        };
        event
    }

    /// A row of one text part per `(kind, text)`, as Codex 0.179.0 writes it.
    fn message(role: &str, parts: &[(&str, &str)]) -> Value {
        let content: Vec<Value> = parts
            .iter()
            .map(|(_, text)| json!({"type": "input_text", "text": text}))
            .collect();
        let kinds: Vec<&str> = parts.iter().map(|(kind, _)| *kind).collect();
        json!({"type": "response_item", "payload": {"type": "message", "id": "msg_1", "role": role, "content": content,
            "internal_chat_message_metadata_passthrough": {"turn_id": "t1", "content_item_kinds": kinds}}})
    }

    #[test]
    fn codex_text_that_the_harness_injected_is_never_human() {
        let agents_md = (
            "agents_md.instructions",
            "# AGENTS.md instructions for /repo\n\n<INSTRUCTIONS>\nRun the tests\n</INSTRUCTIONS>",
        );
        let environment = (
            "environments.environment_context",
            "<environment_context>\n  <cwd>/repo</cwd>\n</environment_context>",
        );
        let goal = "<codex_internal_context>\nKeep going\n</codex_internal_context>";
        for parts in [
            vec![agents_md],
            vec![agents_md, environment],
            vec![(
                "skills.selected_skill_instructions",
                "<skill>\n<name>demo</name>\n</skill>",
            )],
            vec![("goal.internal_context", goal)],
            vec![("user.goal", goal)],
            vec![("generic.turn_aborted", "<turn_aborted>\nInterrupted\n</turn_aborted>")],
            vec![("user.text", "Fix the retry"), environment],
        ] {
            let event = parse(&message("user", &parts));
            assert_eq!(event.provenance, Provenance::Reminder, "{parts:?}");
        }
    }

    #[test]
    fn a_prompt_is_human_whatever_it_looks_like_and_whatever_is_attached() {
        for parts in [
            vec![("user.text", "Fix the retry")],
            vec![("user.text", "# AGENTS.md instructions should be shorter")],
            vec![("user.text", "[ctx] turn 3 is what the meter said")],
            vec![
                ("user.text", "<image name=[Image #1] path=\"/repo/a.png\">"),
                ("user.image", ""),
                ("user.text", "</image>"),
                ("user.text", "Match this"),
            ],
        ] {
            let event = parse(&message("user", &parts));
            assert_eq!(event.provenance, Provenance::Human, "{parts:?}");
        }
    }

    #[test]
    fn a_user_row_that_does_not_say_what_it_holds_is_unattributed() {
        for metadata in [json!({"turn_id": "t1"}), json!({"content_item_kinds": []}), Value::Null] {
            let mut row = message("user", &[("user.text", "Fix the retry")]);
            row["payload"]["internal_chat_message_metadata_passthrough"] = metadata;
            assert_eq!(parse(&row).provenance, Provenance::Unattributed, "{row}");
        }
    }

    #[test]
    fn what_a_hook_adds_is_told_apart_from_codex_s_own_instructions() {
        for (kind, provenance) in [
            ("hooks.additional_context", Provenance::HookInjected),
            ("permissions.instructions", Provenance::System),
        ] {
            let event = parse(&message("developer", &[(kind, "[ctx] turn 3 (last) | 42.0k/200.0k")]));
            assert_eq!(event.provenance, provenance, "{kind}");
        }
    }

    #[test]
    fn a_message_from_another_agent_is_archived_as_a_peer_s() {
        let header = "Message Type: MESSAGE\nTask name: /root\nSender: /root/reviewer\nPayload:\n";
        let readable = json!([{"type": "input_text", "text": format!("{header}The retry never stops")}]);
        let encrypted = json!([{"type": "input_text", "text": header},
            {"type": "encrypted_content", "encrypted_content": "b3BhcXVl"}]);
        for (content, said) in [
            (readable, "The retry never stops"),
            (encrypted, "Sender: /root/reviewer"),
        ] {
            let event = parse(
                &json!({"type": "response_item", "payload": {"type": "agent_message", "id": "amsg_1",
                "author": "/root/reviewer", "recipient": "/root", "content": content}}),
            );
            assert_eq!(event.provenance, Provenance::Peer);
            assert!(event.text.contains(said), "{}", event.text);
            assert!(!event.text.contains("b3BhcXVl"), "{}", event.text);
        }
    }

    #[test]
    fn a_compaction_without_a_readable_summary_still_says_that_it_happened() {
        for payload in [json!({"message": ""}), json!({})] {
            let event = parse(&json!({"type": "compacted", "payload": payload}));
            assert!(event.is_compaction_boundary);
            assert_eq!(event.text, "Conversation compacted");
        }
        let event = parse(&json!({"type": "compacted", "payload": {"message": "The retry is fixed"}}));
        assert_eq!(event.text, "The retry is fixed");
    }

    #[test]
    fn a_file_change_is_indexed_as_its_paths() {
        for status in ["completed", "failed"] {
            let event = parse(
                &json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
                "type": "FileChange", "status": status, "changes": {
                    "/repo/src/backoff.rs": {"type": "add", "content": "pub fn wait() {}\n"},
                    "/repo/src/client.rs": {"type": "update", "unified_diff": "@@", "move_path": null},
                    "/repo/src/old.rs": {"type": "update", "unified_diff": "@@", "move_path": "/repo/src/new.rs"}}}}}),
            );
            assert_eq!(
                event.text,
                "/repo/src/backoff.rs\n/repo/src/client.rs\n/repo/src/new.rs"
            );
        }
    }
}
