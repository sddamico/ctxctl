use std::path::Path;

use ctxctl_domain::{EffectStatus, EventPayload, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::Value;

use crate::shell::command_effects;
use crate::{ParseError, ParsedEvent};

/// The thread ID that ends a rollout's name, `rollout-<timestamp>-<uuid>.jsonl`.
pub fn codex_thread_id(rollout: &Path) -> Option<String> {
    let segments: Vec<&str> = rollout.file_stem()?.to_str()?.split('-').collect();
    let uuid = segments.get(segments.len().checked_sub(5)?..)?.join("-");
    (uuid.len() == 36 && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')).then_some(uuid)
}

pub fn parse_codex_line(line: &str) -> Result<Option<ParsedEvent>, ParseError> {
    let v: Value = serde_json::from_str(line)?;
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let payload = obj.get("payload").and_then(Value::as_object);

    match kind {
        "compacted" => {
            let msg = payload
                .and_then(|p| p.get("message"))
                .and_then(Value::as_str)
                // Empty when Codex keeps the summary encrypted.
                .filter(|m| !m.trim().is_empty())
                .unwrap_or("Conversation compacted")
                .to_string();
            Ok(Some(ParsedEvent {
                provenance: Provenance::CompactSummary,
                payload: EventPayload::Text { text: msg.clone() },
                text_for_index: msg,
                tool_name: None,
                tool_call_ids: Vec::new(),
                tool_effects: Vec::new(),
                confirmations: Vec::new(),
                is_compaction_boundary: true,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        "turn_context" => Ok(payload
            .and_then(|p| p.get("model")?.as_str())
            .map(|model| session_facts(Some(model.to_string()), None, None))),
        "event_msg" => parse_event_msg(payload),
        "response_item" => parse_response_item(payload),
        _ => Ok(None),
    }
}

fn parse_event_msg(payload: Option<&serde_json::Map<String, Value>>) -> Result<Option<ParsedEvent>, ParseError> {
    let Some(p) = payload else {
        return Ok(None);
    };
    match p.get("type").and_then(Value::as_str) {
        Some("token_count") => {}
        Some("item_completed") => return Ok(p.get("item").and_then(parse_completed_item)),
        _ => return Ok(None),
    }
    let Some(info) = p.get("info").and_then(Value::as_object) else {
        return Ok(None);
    };
    // Codex sometimes repeats a count. The session total only moves when the model replies.
    let usage = info
        .get("last_token_usage")
        .zip(info.get("total_token_usage"))
        .map(|(last, total)| {
            let tokens = |field: &str| last.get(field).and_then(Value::as_u64).unwrap_or(0);
            ReplyUsage {
                reply_id: total.to_string(),
                usage: UsageSnapshot::from_codex(
                    tokens("input_tokens"),
                    tokens("cached_input_tokens"),
                    tokens("output_tokens"),
                ),
            }
        });
    let context_window = info.get("model_context_window").and_then(Value::as_u64);
    if usage.is_none() && context_window.is_none() {
        return Ok(None);
    }
    Ok(Some(session_facts(None, usage, context_window)))
}

/// An event without text, which the archive reads for these facts and doesn't list.
fn session_facts(model: Option<String>, usage: Option<ReplyUsage>, context_window: Option<u64>) -> ParsedEvent {
    ParsedEvent {
        provenance: Provenance::System,
        payload: EventPayload::Text { text: String::new() },
        text_for_index: String::new(),
        tool_name: None,
        tool_call_ids: Vec::new(),
        tool_effects: Vec::new(),
        confirmations: Vec::new(),
        is_compaction_boundary: false,
        model,
        usage,
        context_window,
    }
}

/// Codex runs its tools from inside a script, so the call itself doesn't say what ran.
/// These records do: one per command and per patch, written when it finishes.
fn parse_completed_item(item: &Value) -> Option<ParsedEvent> {
    let status = if item.get("status").and_then(Value::as_str) == Some("completed") {
        EffectStatus::Confirmed
    } else {
        EffectStatus::Attempted
    };
    let effects = match item.get("type").and_then(Value::as_str)? {
        "FileChange" => file_change_effects(item, status),
        "CommandExecution" => executed_effects(item, status),
        _ => return None,
    };
    if effects.is_empty() {
        return None;
    }
    let changed: Vec<&str> = effects.iter().filter_map(changed_path).collect();
    let text = changed.join("\n");
    Some(ParsedEvent {
        provenance: Provenance::ToolResult,
        payload: EventPayload::Text { text: text.clone() },
        text_for_index: text,
        tool_name: None,
        tool_call_ids: Vec::new(),
        tool_effects: effects.into_iter().map(|e| (None, e)).collect(),
        confirmations: Vec::new(),
        is_compaction_boundary: false,
        model: None,
        usage: None,
        context_window: None,
    })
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

fn executed_effects(item: &Value, status: EffectStatus) -> Vec<ToolEffect> {
    let cwd = item.get("cwd").and_then(Value::as_str).unwrap_or("");
    let cwd = Path::new(cwd.strip_prefix("file://").unwrap_or(cwd));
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

fn content_text(item: &serde_json::Map<String, Value>) -> String {
    let texts: Vec<&str> = match item.get("content") {
        Some(Value::Array(parts)) => parts.iter().filter_map(|part| part.get("text")?.as_str()).collect(),
        Some(Value::String(text)) => vec![text],
        _ => Vec::new(),
    };
    texts.join("\n")
}

/// What Codex says each part of a message is, such as `user.text` or `agents_md.instructions`.
/// Empty in rows from versions that didn't record it.
fn content_kinds(message: &serde_json::Map<String, Value>) -> Vec<&str> {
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

fn parse_response_item(payload: Option<&serde_json::Map<String, Value>>) -> Result<Option<ParsedEvent>, ParseError> {
    let Some(p) = payload else {
        return Ok(None);
    };
    let ptype = p.get("type").and_then(Value::as_str).unwrap_or("");
    match ptype {
        "message" => {
            let text = content_text(p);
            if text.is_empty() {
                return Ok(None);
            }
            let role = p.get("role").and_then(Value::as_str).unwrap_or("");
            let provenance = message_provenance(role, &content_kinds(p));
            Ok(Some(ParsedEvent {
                provenance,
                payload: EventPayload::Text { text: text.clone() },
                text_for_index: text,
                tool_name: None,
                tool_call_ids: Vec::new(),
                tool_effects: Vec::new(),
                confirmations: Vec::new(),
                is_compaction_boundary: false,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        "agent_message" => {
            // What another agent sent to this one. The part that it encrypts can't be archived.
            let text = content_text(p);
            if text.is_empty() {
                return Ok(None);
            }
            Ok(Some(ParsedEvent {
                provenance: Provenance::Peer,
                payload: EventPayload::Text { text: text.clone() },
                text_for_index: text,
                tool_name: None,
                tool_call_ids: Vec::new(),
                tool_effects: Vec::new(),
                confirmations: Vec::new(),
                is_compaction_boundary: false,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        "function_call" | "custom_tool_call" => {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let call_id = p.get("call_id").and_then(Value::as_str).map(str::to_string);
            let args_raw = p
                .get("arguments")
                .or_else(|| p.get("input"))
                .map(|a| a.as_str().map_or_else(|| a.to_string(), str::to_string))
                .unwrap_or_default();
            let text = format!("[tool_call:{name}] {args_raw}");
            Ok(Some(ParsedEvent {
                provenance: Provenance::Assistant,
                payload: EventPayload::Text { text: text.clone() },
                text_for_index: text,
                tool_name: (!name.is_empty()).then_some(name),
                tool_call_ids: call_id.iter().cloned().collect(),
                tool_effects: Vec::new(),
                confirmations: Vec::new(),
                is_compaction_boundary: false,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        "function_call_output" | "custom_tool_call_output" => {
            let output = match p.get("output") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            Ok(Some(ParsedEvent {
                provenance: Provenance::ToolResult,
                payload: EventPayload::Text { text: output.clone() },
                text_for_index: output,
                tool_name: None,
                tool_call_ids: Vec::new(),
                tool_effects: Vec::new(),
                confirmations: Vec::new(),
                is_compaction_boundary: false,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(row: &Value) -> ParsedEvent {
        parse_codex_line(&row.to_string()).unwrap().unwrap()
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
            assert!(event.text_for_index.contains(said), "{}", event.text_for_index);
            assert!(!event.text_for_index.contains("b3BhcXVl"), "{}", event.text_for_index);
        }
    }

    #[test]
    fn a_compaction_without_a_readable_summary_still_says_that_it_happened() {
        for payload in [json!({"message": ""}), json!({})] {
            let event = parse(&json!({"type": "compacted", "payload": payload}));
            assert!(event.is_compaction_boundary);
            assert_eq!(event.text_for_index, "Conversation compacted");
        }
        let event = parse(&json!({"type": "compacted", "payload": {"message": "The retry is fixed"}}));
        assert_eq!(event.text_for_index, "The retry is fixed");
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
                event.text_for_index,
                "/repo/src/backoff.rs\n/repo/src/client.rs\n/repo/src/new.rs"
            );
        }
    }
}
