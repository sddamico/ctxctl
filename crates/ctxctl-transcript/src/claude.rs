use std::path::Path;

use ctxctl_domain::{EffectStatus, METER_PREFIX, Provenance, ReplyUsage, ToolEffect, UsageSnapshot};
use serde_json::{Map, Value};

use crate::shell::command_effects;
use crate::{EventPayload, Facts, ParseOutcome, ParsedEvent, ToolConfirmation, ToolOutcome, type_of};

/// Model name on the rows Claude Code writes for tools that ran inside its `REPL`. No model replied,
/// and their usage is all zeros.
const SYNTHETIC_MODEL: &str = "<synthetic>";

const POLL_EVENTS: &str = "poll_events";
const TASK_NOTIFICATION: &str = "task-notification";

/// Types of row that are left out. One that is in neither of these lists is `Unrecognized`.
const BOOKKEEPING: &[&str] = &[
    "agent-name",
    "ai-title",
    "api-request",
    "api-request-blob",
    "api-request-route",
    "api-request-shape",
    "atis-latch",
    "bridge-session",
    "call-started",
    "continued-in",
    "cost-state",
    "custom-title",
    "data-flow-incomplete",
    "data-flow-records",
    "declined-call",
    "derived-from",
    "file-history-delta",
    "file-history-snapshot",
    "fork-context-ref",
    "last-prompt",
    "mode",
    "permission-mode",
    "pr-link",
    "progress",
    "queue-operation",
    "relocated",
    "repl-mode",
    "session-owner",
    "tools-used",
];

const BOOKKEEPING_ATTACHMENTS: &[&str] = &[
    "agent_listing_delta",
    "auto_mode",
    "auto_mode_exit",
    "command_permissions",
    "compact_file_reference",
    "credential_org",
    "critical_system_reminder",
    "date",
    "date_change",
    "deferred_tools_delta",
    "deferred_tools_record",
    "diagnostics",
    "edited_text_file",
    "environment",
    "file",
    "hook_additional_context",
    "hook_cancelled",
    "hook_non_blocking_error",
    "hook_success",
    "hook_system_message",
    "inlined_image_paths",
    "instructions",
    "invoked_skills",
    "mcp_instructions_delta",
    "model",
    "nested_memory",
    "output_style",
    "output_style_instructions",
    "peer_mention",
    "plan_file_reference",
    "plan_mode",
    "plan_mode_exit",
    "plan_mode_reentry",
    "prompt_snapshot",
    "read_truncation_notice",
    "remote_session_change",
    "repl_mcp_needs_auth",
    "repl_mcp_servers",
    "session_context",
    "session_cron_carry",
    "silent_turn_reminder",
    "skill_listing",
    "skill_mention",
    "task_reminder",
    "task_status",
    "team_context",
    "thinking_drop",
    "total_tokens_reminder",
];

pub(crate) fn parse_row(row: &Map<String, Value>) -> ParseOutcome {
    let kind = type_of(row);
    let parsed = match kind {
        "system" => Some(parse_system(row)),
        "user" => parse_message(row, row.get("message").and_then(|m| m.get("content"))),
        "attachment" => return parse_attachment(row),
        "assistant" => parse_assistant(row),
        kind if BOOKKEEPING.contains(&kind) => Some(ParseOutcome::Bookkeeping),
        _ => None,
    };
    parsed.unwrap_or_else(|| ParseOutcome::unrecognized(&[kind]))
}

fn parse_system(row: &Map<String, Value>) -> ParseOutcome {
    let subtype = row.get("subtype").and_then(Value::as_str);
    let content = row.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    let is_compaction_boundary = matches!(subtype, Some("compact_boundary" | "microcompact_boundary"));
    let provenance = if is_compaction_boundary {
        Provenance::CompactSummary
    } else if content.starts_with(METER_PREFIX) {
        Provenance::HookInjected
    } else {
        Provenance::System
    };
    let event = ParsedEvent {
        is_compaction_boundary,
        ..ParsedEvent::new(provenance, content)
    };
    ParseOutcome::new(event, Facts::default())
}

/// A prompt sent while the model works is recorded only as a `queued_command` attachment. One that
/// waits for the turn to end gets a `user` row and no attachment, so neither is archived twice.
fn parse_attachment(row: &Map<String, Value>) -> ParseOutcome {
    let attachment = row.get("attachment").and_then(Value::as_object);
    let kind = attachment.map_or("", type_of);
    let parsed = match (kind, attachment) {
        ("queued_command", Some(queued)) => parse_message(queued, queued.get("prompt")),
        (POLL_EVENTS, Some(polled)) => parse_poll_events(polled),
        (kind, _) if BOOKKEEPING_ATTACHMENTS.contains(&kind) => Some(ParseOutcome::Bookkeeping),
        _ => None,
    };
    parsed.unwrap_or_else(|| ParseOutcome::unrecognized(&["attachment", kind]))
}

/// What the `REPL`'s scripts printed and returned, when Claude Code hands it over beside the conversation.
/// The model can also fetch it with `Poll`. That is a tool result like any other, and its row here is empty.
fn parse_poll_events(attachment: &Map<String, Value>) -> Option<ParseOutcome> {
    let list = |field: &str| attachment.get(field).and_then(Value::as_array);
    let (kinds, envelopes) = list("kinds")
        .zip(list("envelopes"))
        .filter(|(kinds, envelopes)| kinds.len() == envelopes.len())?;
    let mut results = Vec::new();
    for (kind, envelope) in kinds.iter().zip(envelopes) {
        match kind.as_str()? {
            "repl-eval" => results.push(envelope.as_str()?),
            // How long a script has been running.
            "repl-status" => {}
            kind => return Some(ParseOutcome::unrecognized(&["attachment", POLL_EVENTS, kind])),
        }
    }
    let event = ParsedEvent {
        tool_name: Some("REPL".into()),
        ..ParsedEvent::new(Provenance::ToolResult, results.join("\n"))
    };
    Some(ParseOutcome::new(event, Facts::default()))
}

/// Parses `content` under the sender that `envelope`, the object holding it, names. `None` when there is
/// no content that a message can have.
fn parse_message(envelope: &Map<String, Value>, content: Option<&Value>) -> Option<ParseOutcome> {
    let is_compact_summary = envelope
        .get("isCompactSummary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin_kind = envelope
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .or_else(|| {
            // Claude Code gives no origin with the notification that the user stopped a task.
            let mode = envelope.get("commandMode").and_then(Value::as_str);
            mode.filter(|mode| *mode == TASK_NOTIFICATION)
        });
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
                                outcome: if is_error {
                                    ToolOutcome::Failed
                                } else {
                                    ToolOutcome::Succeeded
                                },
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
        _ => return None,
    }

    let joined = texts.join("\n");
    // The result of a command in the background only says that it started.
    if envelope
        .get("toolUseResult")
        .and_then(|r| r.get("backgroundTaskId"))
        .is_some()
    {
        confirmations.clear();
    }
    if origin_kind == Some(TASK_NOTIFICATION) {
        confirmations.extend(ended_in_background(&joined));
    }
    let provenance = if is_compact_summary {
        Provenance::CompactSummary
    } else if saw_tool_result {
        Provenance::ToolResult
    } else if joined.trim_start().starts_with(METER_PREFIX) {
        Provenance::HookInjected
    } else if joined.trim_start().starts_with("<system-reminder>") {
        Provenance::Reminder
    } else {
        match (origin_kind, prompt_source) {
            // `claude -p` gives its prompt no origin. Hook feedback and the host's own messages never
            // carry these sources, though a task notification can, beside its origin.
            (Some("human"), _) | (None, Some("sdk" | "typed")) => Provenance::Human,
            (Some("peer" | "coordinator"), _) => Provenance::Peer,
            (Some(TASK_NOTIFICATION), _) => Provenance::Reminder,
            _ => Provenance::Unattributed,
        }
    };

    let payload = match saw_image {
        Some(media_type) if joined.is_empty() => EventPayload::Image { media_type },
        _ => EventPayload::Text,
    };
    let event = ParsedEvent {
        payload,
        tool_name,
        ..ParsedEvent::new(provenance, joined)
    };
    // Claude Code leaves the result of a `Write` or `Edit` empty when it succeeds. It still confirms the call.
    let facts = Facts {
        confirmations,
        ..Facts::default()
    };
    Some(ParseOutcome::new(event, facts))
}

/// How a command in the background ended, from the notification that it did.
fn ended_in_background(notification: &str) -> Option<ToolConfirmation> {
    // The summary quotes the command, which can hold the same tags.
    let (named, _) = notification.split_once("<summary>")?;
    let tagged = |tag: &str| {
        let (_, rest) = named.split_once(&format!("<{tag}>"))?;
        Some(rest.split_once(&format!("</{tag}>"))?.0)
    };
    let outcome = match tagged("status")? {
        "completed" => ToolOutcome::Succeeded,
        "failed" | "killed" | "stopped" => ToolOutcome::Failed,
        _ => return None,
    };
    let call_id = tagged("tool-use-id")?.to_string();
    Some(ToolConfirmation { call_id, outcome })
}

/// `None` for a row without a message.
fn parse_assistant(row: &Map<String, Value>) -> Option<ParseOutcome> {
    let msg = row.get("message")?.as_object()?;
    let model = msg
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| *m != SYNTHETIC_MODEL)
        .map(str::to_string);
    // Each content block gets its own row, and every one repeats the message's ID and usage.
    let reply_id = msg.get("id").or_else(|| row.get("uuid")).and_then(Value::as_str);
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

    let cwd = row.get("cwd").and_then(Value::as_str).map(Path::new);
    let mut texts = Vec::new();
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

    let text = texts.join("\n");
    if text.is_empty() && usage.is_none() && tool_effects.is_empty() {
        return Some(ParseOutcome::Bookkeeping);
    }
    let event = ParsedEvent {
        tool_name: first_tool_name,
        tool_effects,
        ..ParsedEvent::new(Provenance::Assistant, text)
    };
    let facts = Facts {
        model,
        usage,
        ..Facts::default()
    };
    Some(ParseOutcome::new(event, facts))
}

fn extract_claude_tool_effects(name: &str, input: Option<&Value>, cwd: Option<&Path>) -> Vec<ToolEffect> {
    let field = |key| input.and_then(|i| i.get(key)).and_then(Value::as_str);
    let path = ["file_path", "notebook_path", "path"]
        .into_iter()
        .find_map(field)
        .filter(|path| !path.is_empty())
        .map(str::to_string);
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
    use serde_json::json;

    #[test]
    fn what_a_script_printed_is_archived_and_its_progress_is_not() {
        let parsed = |kinds: &[&str]| {
            let envelopes: Vec<String> = kinds.iter().map(|kind| format!("<event>{kind}</event>")).collect();
            let attachment = json!({"type": "poll_events", "kinds": kinds, "envelopes": envelopes});
            parse_row(
                json!({"type": "attachment", "attachment": attachment})
                    .as_object()
                    .unwrap(),
            )
        };
        for (kinds, text) in [
            (["repl-eval"].as_slice(), "<event>repl-eval</event>"),
            (&["repl-status", "repl-eval"], "<event>repl-eval</event>"),
            (
                &["repl-eval", "repl-eval"],
                "<event>repl-eval</event>\n<event>repl-eval</event>",
            ),
        ] {
            let ParseOutcome::Event(event, facts) = parsed(kinds) else {
                panic!("{kinds:?} is no event");
            };
            assert_eq!((event.provenance, event.text.as_str()), (Provenance::ToolResult, text));
            assert_eq!(event.tool_name.as_deref(), Some("REPL"));
            assert_eq!(facts, Facts::default());
        }
        for kinds in [[].as_slice(), &["repl-status"]] {
            assert_eq!(parsed(kinds), ParseOutcome::Bookkeeping, "{kinds:?}");
        }
        // Counted rather than archived in part.
        let kind = "attachment.poll_events.new-kind".into();
        assert_eq!(parsed(&["repl-eval", "new-kind"]), ParseOutcome::Unrecognized { kind });
    }

    #[test]
    fn each_prompt_is_archived_once_under_who_sent_it() {
        use Provenance::{Human, Peer, Reminder, Unattributed};

        let events: Vec<ParsedEvent> = include_str!("../../../tests/fixtures/transcripts/claude_prompts.jsonl")
            .lines()
            .filter_map(|line| match parse_row(&serde_json::from_str(line).unwrap()) {
                ParseOutcome::Event(event, _) => Some(event),
                ParseOutcome::Facts(_) | ParseOutcome::Bookkeeping | ParseOutcome::Unrecognized { .. } => None,
            })
            .collect();
        let archived: Vec<(Provenance, &str)> = events
            .iter()
            .map(|event| (event.provenance, event.text.as_str()))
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
