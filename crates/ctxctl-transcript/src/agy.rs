use ctxctl_domain::{EffectStatus, EventPayload, Provenance, ToolEffect, UsageSnapshot};
use serde_json::Value;

use crate::{ParseError, ParsedEvent};

pub fn parse_agy_line(line: &str) -> Result<Option<ParsedEvent>, ParseError> {
    let v: Value = serde_json::from_str(line)?;
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
    let content = obj.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    let truncated = obj
        .get("truncated_fields")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());

    match kind {
        "USER_INPUT" => {
            let provenance = if source == "USER_EXPLICIT" {
                Provenance::Human
            } else {
                Provenance::Unattributed
            };
            Ok(Some(ParsedEvent {
                provenance,
                payload: make_payload(&content, truncated),
                text_for_index: content,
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
        "PLANNER_RESPONSE" => {
            let model = obj.get("model").and_then(Value::as_str).map(str::to_string);
            let usage = if obj.contains_key("input_tokens") || obj.contains_key("cache_read_tokens") {
                Some(UsageSnapshot::from_agy(
                    obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                    obj.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0),
                    obj.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                ))
            } else {
                None
            };
            let mut texts = Vec::new();
            if !content.is_empty() {
                texts.push(content);
            }
            let mut tool_effects = Vec::new();
            let mut first_tool_name = None;
            if let Some(Value::Array(calls)) = obj.get("tool_calls") {
                for call in calls {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    if first_tool_name.is_none() && !name.is_empty() {
                        first_tool_name = Some(name.to_string());
                    }
                    let args = call.get("args");
                    if let Some(eff) = extract_agy_tool_effect(name, args) {
                        tool_effects.push((None, eff));
                    }
                    if let Some(a) = args {
                        texts.push(format!("[tool_call:{name}] {a}"));
                    }
                }
            }
            let joined = texts.join("\n");
            Ok(Some(ParsedEvent {
                provenance: Provenance::Assistant,
                payload: make_payload(&joined, truncated),
                text_for_index: joined,
                tool_name: first_tool_name,
                tool_call_ids: Vec::new(),
                tool_effects,
                confirmations: Vec::new(),
                is_compaction_boundary: false,
                model,
                usage,
                context_window: None,
            }))
        }
        "GENERIC" => {
            if content.is_empty() {
                return Ok(None);
            }
            Ok(Some(ParsedEvent {
                provenance: Provenance::ToolResult,
                payload: make_payload(&content, truncated),
                text_for_index: content,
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
        "SYSTEM_MESSAGE" => {
            if content.is_empty() {
                return Ok(None);
            }
            let provenance = if content.trim_start().starts_with("[ctx] ") {
                Provenance::HookInjected
            } else {
                Provenance::System
            };
            Ok(Some(ParsedEvent {
                provenance,
                payload: make_payload(&content, truncated),
                text_for_index: content,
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
        "CHECKPOINT" => {
            if content.is_empty() {
                return Ok(None);
            }
            Ok(Some(ParsedEvent {
                provenance: Provenance::CompactSummary,
                payload: make_payload(&content, truncated),
                text_for_index: content,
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
        _ => Ok(None),
    }
}

fn make_payload(text: &str, truncated: bool) -> EventPayload {
    if truncated {
        EventPayload::Truncated {
            preview: text.to_string(),
            original_bytes: None,
        }
    } else {
        EventPayload::Text { text: text.to_string() }
    }
}

fn extract_agy_tool_effect(name: &str, args: Option<&Value>) -> Option<ToolEffect> {
    let obj = args?.as_object()?;
    let path = obj
        .get("Path")
        .or_else(|| obj.get("TargetFile"))
        .or_else(|| obj.get("AbsolutePath"))
        .and_then(Value::as_str);
    match name {
        "read_file" | "view_file" => path.map(|p| ToolEffect::Read {
            path: p.to_string(),
            status: EffectStatus::Confirmed,
        }),
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => path.map(|p| ToolEffect::Edit {
            path: p.to_string(),
            status: EffectStatus::Confirmed,
        }),
        "write_file" | "write_to_file" => path.map(|p| ToolEffect::Create {
            path: p.to_string(),
            status: EffectStatus::Confirmed,
        }),
        "run_command" => obj
            .get("CommandLine")
            .and_then(Value::as_str)
            .map(|cmd| ToolEffect::Exec {
                summary: cmd.chars().take(120).collect(),
                status: EffectStatus::Confirmed,
            }),
        _ => None,
    }
}
