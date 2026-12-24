use ctxctl_domain::{EffectStatus, METER_PREFIX, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::{Map, Value};

use crate::shell::command_effects;
use crate::{EventPayload, ParseError, ParsedEvent, ToolConfirmation};

/// How far the step that a row describes has got.
enum StepStatus {
    Done,
    Failed,
    /// A command that `agy` moved to the background. It never gets a second row.
    Running,
    /// A status this parser doesn't know, which says nothing about the outcome.
    Unrecognized,
}

impl StepStatus {
    fn of(row: &Map<String, Value>) -> Self {
        let exit_code = row.get("exit_code").and_then(Value::as_i64);
        match row.get("status").and_then(Value::as_str) {
            Some("DONE") if exit_code.is_none_or(|code| code == 0) => Self::Done,
            Some("DONE" | "ERROR" | "INVALID" | "CANCELED") => Self::Failed,
            Some("RUNNING") => Self::Running,
            _ => Self::Unrecognized,
        }
    }
}

pub fn parse_agy_line(line: &str) -> Result<Option<ParsedEvent>, ParseError> {
    let v: Value = serde_json::from_str(line)?;
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let source = obj.get("source").and_then(Value::as_str).unwrap_or("");
    let content = obj.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    let step_index = obj.get("step_index").and_then(Value::as_u64);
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
                let tokens = |field: &str| obj.get(field).and_then(Value::as_u64).unwrap_or(0);
                step_index.map(|step| ReplyUsage {
                    reply_id: step.to_string(),
                    usage: UsageSnapshot::from_agy(
                        tokens("input_tokens"),
                        tokens("cache_read_tokens"),
                        tokens("output_tokens"),
                    ),
                })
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
                for (steps_after_reply, call) in (1u64..).zip(calls) {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    if first_tool_name.is_none() && !name.is_empty() {
                        first_tool_name = Some(name.to_string());
                    }
                    let args = call.get("args");
                    // Results carry no call ID. They take the steps right after the reply, in call order.
                    let result_step = step_index
                        .and_then(|step| step.checked_add(steps_after_reply))
                        .map(|step| step.to_string());
                    let effects = extract_agy_tool_effects(name, args);
                    tool_effects.extend(effects.into_iter().map(|effect| (result_step.clone(), effect)));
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
            let is_error = match StepStatus::of(obj) {
                StepStatus::Done => Some(false),
                StepStatus::Failed => Some(true),
                StepStatus::Running | StepStatus::Unrecognized => None,
            };
            let confirmations = step_index
                .zip(is_error)
                .map(|(step, is_error)| ToolConfirmation {
                    call_id: step.to_string(),
                    is_error,
                })
                .into_iter()
                .collect();
            Ok(Some(ParsedEvent {
                provenance: Provenance::ToolResult,
                payload: make_payload(&content, truncated),
                text_for_index: content,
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
        "SYSTEM_MESSAGE" => {
            if content.is_empty() {
                return Ok(None);
            }
            let provenance = if content.trim_start().starts_with(METER_PREFIX) {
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

fn extract_agy_tool_effects(name: &str, args: Option<&Value>) -> Vec<ToolEffect> {
    let field = |key| args.and_then(|a| a.get(key)).and_then(Value::as_str);
    let path = field("Path")
        .or_else(|| field("TargetFile"))
        .or_else(|| field("AbsolutePath"))
        .map(str::to_string);
    let status = EffectStatus::Attempted;
    let effect = match name {
        "read_file" | "view_file" => path.map(|path| ToolEffect::Read { path, status }),
        "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
            path.map(|path| ToolEffect::Edit { path, status })
        }
        "write_file" | "write_to_file" => path.map(|path| ToolEffect::Create { path, status }),
        "run_command" => {
            // `agy` doesn't record the directory it ran in.
            return field("CommandLine").map_or_else(Vec::new, |command| command_effects(command, None, status));
        }
        _ => None,
    };
    effect.into_iter().collect()
}
