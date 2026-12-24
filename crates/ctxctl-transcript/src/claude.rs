use std::path::Path;

use ctxctl_domain::{EffectStatus, EventPayload, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::Value;

use crate::shell::command_effects;
use crate::{ParseError, ParsedEvent, ToolConfirmation};

/// Model name on the rows Claude Code writes for tools that ran inside its `REPL`. No model replied,
/// and their usage is all zeros.
const SYNTHETIC_MODEL: &str = "<synthetic>";

const SKIPPED_TYPES: &[&str] = &[
    "data-flow-records",
    "api-request-blob",
    "api-request",
    "queue-operation",
    "last-prompt",
    "session-owner",
    "atis-latch",
    "bridge-session",
    "mode",
    "custom-title",
    "agent-name",
    "permission-mode",
    "repl-mode",
    "progress",
    "file-history-snapshot",
];

pub fn parse_claude_line(line: &str) -> Result<Option<ParsedEvent>, ParseError> {
    let v: Value = serde_json::from_str(line)?;
    let Some(obj) = v.as_object() else {
        return Ok(None);
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if SKIPPED_TYPES.contains(&kind) {
        return Ok(None);
    }

    match kind {
        "system" => parse_system(obj),
        "user" => parse_message(obj, obj.get("message").and_then(|m| m.get("content"))),
        "attachment" => parse_attachment(obj),
        "assistant" => parse_assistant(obj),
        _ => Ok(None),
    }
}

fn parse_system(obj: &serde_json::Map<String, Value>) -> Result<Option<ParsedEvent>, ParseError> {
    let subtype = obj.get("subtype").and_then(Value::as_str).unwrap_or("");
    let content = obj.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    if subtype == "compact_boundary" || subtype == "microcompact_boundary" {
        return Ok(Some(ParsedEvent {
            provenance: Provenance::CompactSummary,
            payload: EventPayload::Text { text: content.clone() },
            text_for_index: content,
            tool_name: None,
            tool_call_ids: Vec::new(),
            tool_effects: Vec::new(),
            confirmations: Vec::new(),
            is_compaction_boundary: true,
            model: None,
            usage: None,
            context_window: None,
        }));
    }
    if content.is_empty() {
        return Ok(None);
    }
    let provenance = if content.starts_with("[ctx] ") {
        Provenance::HookInjected
    } else {
        Provenance::System
    };
    Ok(Some(ParsedEvent {
        provenance,
        payload: EventPayload::Text { text: content.clone() },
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

/// A prompt sent while the model works is recorded only as a `queued_command` attachment. One that
/// waits for the turn to end gets a `user` row and no attachment, so neither is archived twice.
fn parse_attachment(obj: &serde_json::Map<String, Value>) -> Result<Option<ParsedEvent>, ParseError> {
    match obj.get("attachment").and_then(Value::as_object) {
        Some(queued) if queued.get("type").and_then(Value::as_str) == Some("queued_command") => {
            parse_message(queued, queued.get("prompt"))
        }
        _ => Ok(None),
    }
}

/// Parses `content` under the sender that `envelope`, the object holding it, names.
fn parse_message(
    envelope: &serde_json::Map<String, Value>,
    content: Option<&Value>,
) -> Result<Option<ParsedEvent>, ParseError> {
    let is_compact_summary = envelope
        .get("isCompactSummary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin_kind = envelope
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str);
    let prompt_source = envelope.get("promptSource").and_then(Value::as_str);

    let mut texts = Vec::new();
    let mut confirmations = Vec::new();
    let mut saw_tool_result = false;
    let mut saw_image = None;
    let mut tool_name = None;

    match content {
        Some(Value::String(s)) => texts.push(s.clone()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                match btype {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                    "tool_result" => {
                        saw_tool_result = true;
                        if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                            let is_error = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            confirmations.push(ToolConfirmation {
                                call_id: id.to_string(),
                                is_error,
                            });
                        }
                        match block.get("content") {
                            Some(Value::String(s)) => texts.push(s.clone()),
                            Some(Value::Array(parts)) => {
                                for p in parts {
                                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                                        texts.push(t.to_string());
                                    } else if p.get("type").and_then(Value::as_str) == Some("image") {
                                        saw_image = Some(
                                            p.get("source")
                                                .and_then(|s| s.get("media_type"))
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                        if tool_name.is_none() {
                            tool_name = block.get("name").and_then(Value::as_str).map(str::to_string);
                        }
                    }
                    "image" => {
                        saw_image = Some(
                            block
                                .get("source")
                                .and_then(|s| s.get("media_type"))
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        );
                    }
                    _ => {}
                }
            }
        }
        _ => return Ok(None),
    }

    let joined = texts.join("\n");
    let provenance = if is_compact_summary {
        Provenance::CompactSummary
    } else if saw_tool_result {
        Provenance::ToolResult
    } else if joined.trim_start().starts_with("[ctx] ") {
        Provenance::HookInjected
    } else if joined.trim_start().starts_with("<system-reminder>") {
        Provenance::Reminder
    } else {
        match (origin_kind, prompt_source) {
            // `claude -p` gives its prompt no origin. Hook feedback and the host's own messages never
            // carry these sources, though a task notification can, beside its origin.
            (Some("human"), _) | (None, Some("sdk" | "typed")) => Provenance::Human,
            (Some("peer" | "coordinator"), _) => Provenance::Peer,
            (Some("task-notification"), _) => Provenance::Reminder,
            _ => Provenance::Unattributed,
        }
    };

    let payload = if joined.is_empty() {
        if let Some(media_type) = saw_image {
            EventPayload::Image {
                media_type,
                description: None,
            }
        } else if !confirmations.is_empty() {
            // Claude Code emits empty-string tool_result bodies on silent Write/Edit success;
            // keep the parsed event so the store correlates confirmations back to Attempted effects.
            EventPayload::Text { text: String::new() }
        } else {
            return Ok(None);
        }
    } else {
        EventPayload::Text { text: joined.clone() }
    };

    Ok(Some(ParsedEvent {
        provenance,
        payload,
        text_for_index: joined,
        tool_name,
        tool_call_ids: Vec::new(),
        tool_effects: Vec::new(),
        confirmations,
        is_compaction_boundary: false,
        model: None,
        usage: None,
        context_window: None,
    }))
}

fn parse_assistant(obj: &serde_json::Map<String, Value>) -> Result<Option<ParsedEvent>, ParseError> {
    let Some(msg) = obj.get("message").and_then(Value::as_object) else {
        return Ok(None);
    };
    let model = msg
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| *m != SYNTHETIC_MODEL)
        .map(str::to_string);
    // Each content block gets its own row, and every one repeats the message's ID and usage.
    let reply_id = msg.get("id").or_else(|| obj.get("uuid")).and_then(Value::as_str);
    let usage = msg
        .get("usage")
        .and_then(Value::as_object)
        .zip(reply_id)
        .filter(|_| model.is_some())
        .map(|(u, reply_id)| {
            let tokens = |field: &str| u.get(field).and_then(Value::as_u64).unwrap_or(0);
            ReplyUsage {
                reply_id: reply_id.to_string(),
                usage: UsageSnapshot::from_claude(
                    tokens("input_tokens"),
                    tokens("cache_creation_input_tokens"),
                    tokens("cache_read_input_tokens"),
                    tokens("output_tokens"),
                ),
            }
        });

    let cwd = obj.get("cwd").and_then(Value::as_str).map(Path::new);
    let mut texts = Vec::new();
    let mut tool_call_ids = Vec::new();
    let mut tool_effects = Vec::new();
    let mut first_tool_name = None;

    if let Some(Value::Array(blocks)) = msg.get("content") {
        for block in blocks {
            let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
            match btype {
                "text" => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        texts.push(t.to_string());
                    }
                }
                "tool_use" => {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                    if first_tool_name.is_none() && !name.is_empty() {
                        first_tool_name = Some(name.to_string());
                    }
                    if let Some(id) = block.get("id").and_then(Value::as_str) {
                        tool_call_ids.push(id.to_string());
                    }
                    let input = block.get("input");
                    let call_id = block.get("id").and_then(Value::as_str).map(str::to_string);
                    let effects = extract_claude_tool_effects(name, input, cwd);
                    tool_effects.extend(effects.into_iter().map(|effect| (call_id.clone(), effect)));
                    if let Some(inp) = input {
                        texts.push(format!("[tool_use:{name}] {inp}"));
                    }
                }
                _ => {}
            }
        }
    } else if let Some(Value::String(s)) = msg.get("content") {
        texts.push(s.clone());
    }

    let joined = texts.join("\n");
    if joined.is_empty() && usage.is_none() && tool_effects.is_empty() {
        return Ok(None);
    }

    Ok(Some(ParsedEvent {
        provenance: Provenance::Assistant,
        payload: EventPayload::Text { text: joined.clone() },
        text_for_index: joined,
        tool_name: first_tool_name,
        tool_call_ids,
        tool_effects,
        confirmations: Vec::new(),
        is_compaction_boundary: false,
        model,
        usage,
        context_window: None,
    }))
}

fn extract_claude_tool_effects(name: &str, input: Option<&Value>, cwd: Option<&Path>) -> Vec<ToolEffect> {
    let field = |key| input.and_then(|i| i.get(key)).and_then(Value::as_str);
    let path = field("file_path").or_else(|| field("path")).map(str::to_string);
    let status = EffectStatus::Attempted;
    let effect = match name {
        "Read" => path.map(|path| ToolEffect::Read { path, status }),
        "Edit" | "MultiEdit" | "NotebookEdit" => path.map(|path| ToolEffect::Edit { path, status }),
        "Write" => path.map(|path| ToolEffect::Create { path, status }),
        "Bash" => {
            return field("command").map_or_else(Vec::new, |command| command_effects(command, cwd, status));
        }
        _ => None,
    };
    effect.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_prompt_is_archived_once_under_who_sent_it() {
        use Provenance::{Human, Peer, Reminder, Unattributed};

        let events: Vec<ParsedEvent> = include_str!("../../../tests/fixtures/claude_prompts.jsonl")
            .lines()
            .filter_map(|line| parse_claude_line(line).unwrap())
            .collect();
        let archived: Vec<(Provenance, &str)> = events
            .iter()
            .map(|event| (event.provenance, event.text_for_index.as_str()))
            .collect();
        assert_eq!(
            archived,
            [
                (Human, "fix the login test"),
                (Human, "use the staging port"),
                (Human, "and skip the docs"),
                (Peer, "the build is green"),
                (Peer, "stop after the parser"),
                (Reminder, "<task-notification>done</task-notification>"),
                (Unattributed, "sent by a script"),
                (Unattributed, "made up by the host"),
                (Unattributed, "Stop hook feedback:\nrun the tests"),
                (Human, "now commit it"),
                (Reminder, "<task-notification>done</task-notification>"),
            ]
        );
    }
}
