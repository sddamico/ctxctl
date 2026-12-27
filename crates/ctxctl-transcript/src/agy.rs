use ctxctl_domain::{EffectStatus, METER_PREFIX, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::{Map, Value};

use crate::shell::command_effects;
use crate::{EventPayload, Facts, ParseOutcome, ParsedEvent, ToolConfirmation, ToolOutcome, type_of};

fn tool_outcome(step: &Map<String, Value>) -> ToolOutcome {
    let exit_code = step.get("exit_code").and_then(Value::as_i64);
    match step.get("status").and_then(Value::as_str) {
        Some("DONE") if exit_code.is_none_or(|code| code == 0) => ToolOutcome::Succeeded,
        Some("DONE" | "ERROR" | "INVALID" | "CANCELED") => ToolOutcome::Failed,
        // `RUNNING` is a command that `agy` moved to the background. It never gets a second row.
        _ => ToolOutcome::Unknown,
    }
}

pub(crate) fn parse_row(row: &Map<String, Value>) -> ParseOutcome {
    let source = row.get("source").and_then(Value::as_str).unwrap_or("");
    let content = row.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    let step_index = row.get("step_index").and_then(Value::as_u64);
    let is_cut_short = row
        .get("truncated_fields")
        .and_then(Value::as_array)
        .is_some_and(|fields| !fields.is_empty());
    let payload = if is_cut_short {
        EventPayload::Truncated { original_bytes: None }
    } else {
        EventPayload::Text
    };

    let (event, facts) = match type_of(row) {
        "USER_INPUT" => {
            let provenance = if source == "USER_EXPLICIT" {
                Provenance::Human
            } else {
                Provenance::Unattributed
            };
            (ParsedEvent::new(provenance, content), Facts::default())
        }
        "PLANNER_RESPONSE" => parse_reply(row, step_index, content),
        "GENERIC" => {
            let confirmation = step_index.map(|step| ToolConfirmation {
                call_id: step.to_string(),
                outcome: tool_outcome(row),
            });
            let facts = Facts {
                confirmations: confirmation.into_iter().collect(),
                ..Facts::default()
            };
            (ParsedEvent::new(Provenance::ToolResult, content), facts)
        }
        "SYSTEM_MESSAGE" | "ERROR_MESSAGE" | "CHECKPOINT" if content.is_empty() => return ParseOutcome::Bookkeeping,
        // The `error` field of an `ERROR_MESSAGE` only repeats its content.
        "SYSTEM_MESSAGE" | "ERROR_MESSAGE" => {
            let provenance = if content.trim_start().starts_with(METER_PREFIX) {
                Provenance::HookInjected
            } else {
                Provenance::System
            };
            (ParsedEvent::new(provenance, content), Facts::default())
        }
        "CHECKPOINT" => {
            let event = ParsedEvent {
                is_compaction_boundary: true,
                ..ParsedEvent::new(Provenance::CompactSummary, content)
            };
            (event, Facts::default())
        }
        kind => return ParseOutcome::unrecognized(&[kind]),
    };
    ParseOutcome::new(ParsedEvent { payload, ..event }, facts)
}

fn parse_reply(row: &Map<String, Value>, step_index: Option<u64>, content: String) -> (ParsedEvent, Facts) {
    let has_usage = row.contains_key("input_tokens") || row.contains_key("cache_read_tokens");
    // A rewind takes the steps back, so a later reply can have the step of an earlier one.
    let response_id = row.get("response_id").and_then(Value::as_str).map(str::to_string);
    let reply_id = response_id.or_else(|| step_index.map(|step| step.to_string()));
    let usage = reply_id.filter(|_| has_usage).map(|reply_id| {
        let tokens = |field: &str| row.get(field).and_then(Value::as_u64).unwrap_or(0);
        ReplyUsage {
            reply_id,
            usage: UsageSnapshot::from_agy(
                tokens("input_tokens"),
                tokens("cache_read_tokens"),
                tokens("output_tokens"),
            ),
        }
    });
    let mut texts = Vec::new();
    if !content.is_empty() {
        texts.push(content);
    }
    let mut tool_effects = Vec::new();
    let mut first_tool_name = None;
    if let Some(Value::Array(calls)) = row.get("tool_calls") {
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
    let event = ParsedEvent {
        tool_name: first_tool_name,
        tool_effects,
        ..ParsedEvent::new(Provenance::Assistant, texts.join("\n"))
    };
    let facts = Facts {
        model: row.get("model").and_then(Value::as_str).map(str::to_string),
        usage,
        ..Facts::default()
    };
    (event, facts)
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
