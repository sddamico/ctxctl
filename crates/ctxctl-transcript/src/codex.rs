use std::path::Path;

use ctxctl_domain::{EffectStatus, EventPayload, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::Value;

use crate::{ParseError, ParsedEvent, ToolConfirmation};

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
    Ok(Some(ParsedEvent {
        provenance: Provenance::System,
        payload: EventPayload::Text { text: String::new() },
        text_for_index: String::new(),
        tool_name: None,
        tool_call_ids: Vec::new(),
        tool_effects: Vec::new(),
        confirmations: Vec::new(),
        is_compaction_boundary: false,
        model: None,
        usage,
        context_window,
    }))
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
        "CommandExecution" => command_effects(item, status),
        _ => return None,
    };
    if effects.is_empty() {
        return None;
    }
    let changes: Vec<String> = effects
        .iter()
        .filter(|e| e.is_mutation())
        .map(ToolEffect::render_line)
        .collect();
    let text = changes.join("\n");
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

fn command_effects(item: &Value, status: EffectStatus) -> Vec<ToolEffect> {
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
    script.map(|s| exec_effect(s, status)).into_iter().collect()
}

fn exec_effect(command: &str, status: EffectStatus) -> ToolEffect {
    ToolEffect::Exec {
        summary: command.chars().take(120).collect(),
        status,
    }
}

fn parse_response_item(payload: Option<&serde_json::Map<String, Value>>) -> Result<Option<ParsedEvent>, ParseError> {
    let Some(p) = payload else {
        return Ok(None);
    };
    let ptype = p.get("type").and_then(Value::as_str).unwrap_or("");
    match ptype {
        "message" => {
            let role = p.get("role").and_then(Value::as_str).unwrap_or("");
            let mut texts = Vec::new();
            if let Some(Value::Array(parts)) = p.get("content") {
                for part in parts {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        texts.push(t.to_string());
                    }
                }
            } else if let Some(Value::String(s)) = p.get("content") {
                texts.push(s.clone());
            }
            let joined = texts.join("\n");
            if joined.is_empty() {
                return Ok(None);
            }
            let provenance = match role {
                "user" => {
                    if joined.trim_start().starts_with("[ctx] ") {
                        Provenance::HookInjected
                    } else if joined.trim_start().starts_with("<environment_context>")
                        || joined.trim_start().starts_with("<INSTRUCTIONS>")
                    {
                        Provenance::Reminder
                    } else {
                        Provenance::Human
                    }
                }
                "assistant" => Provenance::Assistant,
                "system" | "developer" => Provenance::System,
                _ => Provenance::Unattributed,
            };
            Ok(Some(ParsedEvent {
                provenance,
                payload: EventPayload::Text { text: joined.clone() },
                text_for_index: joined,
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
            let text = p.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            if text.is_empty() {
                return Ok(None);
            }
            Ok(Some(ParsedEvent {
                provenance: Provenance::Assistant,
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
            let effect = extract_codex_tool_effect(&name, &args_raw);
            let text = format!("[tool_call:{name}] {args_raw}");
            Ok(Some(ParsedEvent {
                provenance: Provenance::Assistant,
                payload: EventPayload::Text { text: text.clone() },
                text_for_index: text,
                tool_name: (!name.is_empty()).then_some(name),
                tool_call_ids: call_id.iter().cloned().collect(),
                tool_effects: effect.into_iter().map(|e| (call_id.clone(), e)).collect(),
                confirmations: Vec::new(),
                is_compaction_boundary: false,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        "function_call_output" | "custom_tool_call_output" => {
            let call_id = p.get("call_id").and_then(Value::as_str).map(str::to_string);
            let output = match p.get("output") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            let is_error = output.starts_with("Error:") || output.contains("exit code: 1");
            let confirmations = call_id
                .into_iter()
                .map(|id| ToolConfirmation { call_id: id, is_error })
                .collect();
            Ok(Some(ParsedEvent {
                provenance: Provenance::ToolResult,
                payload: EventPayload::Text { text: output.clone() },
                text_for_index: output,
                tool_name: None,
                tool_call_ids: Vec::new(),
                tool_effects: Vec::new(),
                confirmations,
                is_compaction_boundary: false,
                model: None,
                usage: None,
                context_window: None,
            }))
        }
        _ => Ok(None),
    }
}

fn extract_codex_tool_effect(name: &str, args_raw: &str) -> Option<ToolEffect> {
    let parsed_json: Option<Value> = serde_json::from_str(args_raw).ok();
    let path = parsed_json
        .as_ref()
        .and_then(|v| v.get("path").or_else(|| v.get("file_path")))
        .and_then(Value::as_str);
    match name {
        "read_file" | "view_file" => path.map(|p| ToolEffect::Read {
            path: p.to_string(),
            status: EffectStatus::Attempted,
        }),
        "edit_file" => path.map(|p| ToolEffect::Edit {
            path: p.to_string(),
            status: EffectStatus::Attempted,
        }),
        "write_file" => path.map(|p| ToolEffect::Create {
            path: p.to_string(),
            status: EffectStatus::Attempted,
        }),
        "shell" | "shell_command" => {
            let summary = parsed_json
                .as_ref()
                .and_then(|v| v.get("cmd").or_else(|| v.get("command")))
                .and_then(Value::as_str)
                .unwrap_or(args_raw);
            Some(exec_effect(summary, EffectStatus::Attempted))
        }
        _ => None,
    }
}
