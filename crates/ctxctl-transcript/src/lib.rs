//! Pure per-harness transcript parsers emitting normalized `ctxctl-domain` events and `ToolEffect`s.
//! Hook I/O and filesystem storage do not belong here.

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

mod agy;
mod claude;
mod codex;
mod python;
mod shell;

use ctxctl_domain::{Harness, Provenance, ReplyUsage, ToolEffect};
use serde_json::{Map, Value};
use thiserror::Error;

pub use codex::{codex_rewind_id, codex_session_cwd, codex_thread_id};

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("invalid JSONL record: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

/// What the parser made of one row.
#[derive(Clone, Debug, PartialEq)]
pub enum ParseOutcome {
    /// It holds something to archive.
    Event(ParsedEvent, Facts),
    /// It only says something about the session or its tool calls.
    Facts(Facts),
    /// It is empty, or of a type that the parser leaves out on purpose.
    Bookkeeping,
    /// The parser doesn't know this type of row or how it is built, so what it holds is lost. `kind` is
    /// the transcript's text and can hold anything: redact it like the name of a tool. It is empty when
    /// the row has no type.
    Unrecognized { kind: String },
}

impl ParseOutcome {
    /// An event without content isn't archived, and leaves only its facts.
    fn new(event: ParsedEvent, facts: Facts) -> Self {
        let is_empty = event.payload == EventPayload::Text
            && event.text.is_empty()
            && event.tool_effects.is_empty()
            && !event.is_compaction_boundary;
        if is_empty {
            facts.into()
        } else {
            Self::Event(event, facts)
        }
    }

    /// `types` go from the row's own type down to the innermost one that says what the row is.
    fn unrecognized(types: &[&str]) -> Self {
        let named: Vec<&str> = types.iter().copied().filter(|kind| !kind.is_empty()).collect();
        Self::Unrecognized { kind: named.join(".") }
    }
}

impl From<Facts> for ParseOutcome {
    fn from(facts: Facts) -> Self {
        if facts == Facts::default() {
            Self::Bookkeeping
        } else {
            Self::Facts(facts)
        }
    }
}

/// What a session did, before its text is redacted.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedEvent {
    pub provenance: Provenance,
    pub payload: EventPayload,
    pub text: String,
    pub tool_name: Option<String>,
    /// Each with the ID of the call that will settle it.
    pub tool_effects: Vec<(Option<String>, ToolEffect)>,
    pub is_compaction_boundary: bool,
}

impl ParsedEvent {
    fn new(provenance: Provenance, text: String) -> Self {
        Self {
            provenance,
            payload: EventPayload::Text,
            text,
            tool_name: None,
            tool_effects: Vec::new(),
            is_compaction_boundary: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventPayload {
    Text,
    Image {
        media_type: Option<String>,
    },
    /// The harness cut the text short.
    Truncated {
        original_bytes: Option<u64>,
    },
}

/// What a row says about the session and its tool calls, whether or not it holds an event too.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub model: Option<String>,
    pub usage: Option<ReplyUsage>,
    /// What the context holds now, when the row reports it without a reply.
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub confirmations: Vec<ToolConfirmation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolConfirmation {
    pub call_id: String,
    pub outcome: ToolOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOutcome {
    Succeeded,
    Failed,
    /// The call hasn't ended, or its row doesn't say how it did.
    Unknown,
}

/// Version of what `parse_line` extracts per harness. Raise a harness's version when its parser
/// changes, so archives indexed by the old one are rebuilt.
pub fn parser_version(harness: Harness) -> u32 {
    match harness {
        Harness::Claude => 5,
        Harness::Codex => 5,
        Harness::Agy => 5,
    }
}

/// Fails on a line that isn't a JSON object.
pub fn parse_line(harness: Harness, line: &str) -> Result<ParseOutcome, ParseError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(ParseOutcome::Bookkeeping);
    }
    let row: Map<String, Value> = serde_json::from_str(trimmed)?;
    Ok(match harness {
        Harness::Claude => claude::parse_row(&row),
        Harness::Codex => codex::parse_row(&row),
        Harness::Agy => agy::parse_row(&row),
    })
}

fn type_of(object: &Map<String, Value>) -> &str {
    object.get("type").and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::EffectStatus;
    use serde_json::json;

    fn outcome(harness: Harness, row: &Value) -> ParseOutcome {
        parse_line(harness, &row.to_string()).unwrap()
    }

    fn parse(harness: Harness, row: &Value) -> ParsedEvent {
        let ParseOutcome::Event(event, _) = outcome(harness, row) else {
            panic!("{row} is no event");
        };
        event
    }

    fn facts(harness: Harness, row: &Value) -> Facts {
        let (ParseOutcome::Event(_, facts) | ParseOutcome::Facts(facts)) = outcome(harness, row) else {
            panic!("{row} has no facts");
        };
        facts
    }

    /// The rows that hold an event, or only facts.
    fn parse_all(harness: Harness, transcript: &str) -> Vec<(Option<ParsedEvent>, Facts)> {
        let outcomes = transcript.lines().map(|line| parse_line(harness, line).unwrap());
        outcomes
            .filter_map(|outcome| match outcome {
                ParseOutcome::Event(event, facts) => Some((Some(event), facts)),
                ParseOutcome::Facts(facts) => Some((None, facts)),
                ParseOutcome::Bookkeeping | ParseOutcome::Unrecognized { .. } => None,
            })
            .collect()
    }

    fn events(harness: Harness, transcript: &str) -> Vec<ParsedEvent> {
        parse_all(harness, transcript)
            .into_iter()
            .filter_map(|(event, _)| event)
            .collect()
    }

    #[test]
    fn a_type_that_no_parser_knows_is_named() {
        let unrecognized = |kind: &str| ParseOutcome::Unrecognized { kind: kind.into() };
        for (harness, row, kind) in [
            (Harness::Claude, json!({"type": "new-row"}), "new-row"),
            (Harness::Claude, json!({"message": {}}), ""),
            (
                Harness::Claude,
                json!({"type": "user", "message": {"text": "moved"}}),
                "user",
            ),
            (Harness::Claude, json!({"type": "assistant"}), "assistant"),
            (
                Harness::Claude,
                json!({"type": "attachment", "attachment": {"type": "new_prompt"}}),
                "attachment.new_prompt",
            ),
            (
                Harness::Claude,
                json!({"type": "attachment", "attachment": {"type": "queued_command"}}),
                "attachment.queued_command",
            ),
            (
                Harness::Claude,
                json!({"type": "attachment", "attachment": {"type": "poll_events", "kinds": ["repl-eval"], "envelopes": []}}),
                "attachment.poll_events",
            ),
            (Harness::Codex, json!({"type": "new_row"}), "new_row"),
            (
                Harness::Codex,
                json!({"type": "response_item", "payload": {"type": "new_item"}}),
                "response_item.new_item",
            ),
            (Harness::Codex, json!({"type": "response_item"}), "response_item"),
            (
                Harness::Codex,
                json!({"type": "event_msg", "payload": {"type": "new_event"}}),
                "event_msg.new_event",
            ),
            (
                Harness::Codex,
                json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "New"}}}),
                "event_msg.item_completed.New",
            ),
            (
                Harness::Agy,
                json!({"step_index": 1, "type": "NEW_STEP", "content": "words"}),
                "NEW_STEP",
            ),
        ] {
            assert_eq!(outcome(harness, &row), unrecognized(kind), "{row}");
        }
    }

    #[test]
    fn a_row_that_is_known_to_hold_nothing_is_bookkeeping() {
        for (harness, row) in [
            (Harness::Claude, json!({"type": "mode"})),
            (
                Harness::Claude,
                json!({"type": "attachment", "attachment": {"type": "hook_success"}}),
            ),
            (Harness::Claude, json!({"type": "system", "subtype": "turn_duration"})),
            (Harness::Codex, json!({"type": "session_meta", "payload": {}})),
            (
                Harness::Codex,
                json!({"type": "event_msg", "payload": {"type": "task_started"}}),
            ),
            (
                Harness::Codex,
                json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {"type": "Reasoning"}}}),
            ),
            (
                Harness::Codex,
                json!({"type": "response_item", "payload": {"type": "reasoning"}}),
            ),
            (
                Harness::Agy,
                json!({"step_index": 1, "type": "SYSTEM_MESSAGE", "content": ""}),
            ),
        ] {
            assert_eq!(outcome(harness, &row), ParseOutcome::Bookkeeping, "{row}");
        }
    }

    #[test]
    fn a_line_that_is_not_an_object_is_an_error() {
        for line in ["{", "[1]", "null", "7"] {
            for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
                assert!(parse_line(harness, line).is_err(), "{line}");
            }
        }
    }

    #[test]
    fn claude_fixture_distinguishes_human_peer_compact_and_skips_bookkeeping() {
        let body = include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl");
        let rows = parse_all(Harness::Claude, body);
        let events = events(Harness::Claude, body);

        // 7 lines total; last line is data-flow-records (skipped) -> 6 events.
        assert_eq!(events.len(), 6);
        let humans: Vec<_> = events.iter().filter(|e| e.provenance == Provenance::Human).collect();
        assert_eq!(humans.len(), 1);
        assert!(humans[0].text.contains("src/auth/token.rs"));

        assert_eq!(events[1].provenance, Provenance::Assistant);
        assert_eq!(rows[1].1.usage.as_ref().unwrap().usage.context_tokens, 19_200);
        assert_eq!(events[1].tool_effects.len(), 1);
        assert_eq!(events[2].provenance, Provenance::ToolResult);
        assert_eq!(rows[2].1.confirmations.len(), 1);
        assert_eq!(rows[2].1.confirmations[0].call_id, "toolu_01read");
        assert!(events[3].is_compaction_boundary);
        assert_eq!(events[4].provenance, Provenance::CompactSummary);
        assert_eq!(events[5].provenance, Provenance::Peer);
    }

    #[test]
    fn codex_fixture_normalizes_usage_and_compaction() {
        let body = include_str!("../../../tests/fixtures/transcripts/codex_sample.jsonl");
        let rows = parse_all(Harness::Codex, body);
        let usage: Vec<&Facts> = rows
            .iter()
            .map(|(_, facts)| facts)
            .filter(|f| f.usage.is_some())
            .collect();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].usage.as_ref().unwrap().usage.context_tokens, 42_000);
        assert_eq!(usage[0].context_window, Some(200_000));

        // The rest are session_meta, which is skipped, and the token count.
        let events = events(Harness::Codex, body);
        assert_eq!(events.len(), 6);
        assert_eq!(events[0].provenance, Provenance::Reminder);
        assert_eq!(events[1].provenance, Provenance::Human);
        assert_eq!(events[2].tool_name.as_deref(), Some("read_file"));
        assert_eq!(events[3].provenance, Provenance::ToolResult);
        assert_eq!(events[4].provenance, Provenance::Peer);
        assert!(events[5].is_compaction_boundary);
    }

    #[test]
    fn codex_effects_come_from_what_its_scripts_ran() {
        let body = include_str!("../../../tests/fixtures/transcripts/codex_script_tools.jsonl");
        let effects: Vec<ToolEffect> = events(Harness::Codex, body)
            .into_iter()
            .flat_map(|e| e.tool_effects.into_iter().map(|(_, effect)| effect))
            .collect();

        use EffectStatus::{Attempted, Confirmed};
        assert_eq!(
            effects,
            [
                ToolEffect::Read {
                    path: "/repo/src/client.rs".into(),
                    status: Confirmed
                },
                ToolEffect::Create {
                    path: "/repo/src/backoff.rs".into(),
                    status: Confirmed
                },
                ToolEffect::Edit {
                    path: "/repo/src/client.rs".into(),
                    status: Confirmed
                },
                ToolEffect::Exec {
                    summary: "cargo test && git status".into(),
                    status: Attempted
                },
            ]
        );
    }

    #[test]
    fn codex_names_its_model_at_the_start_of_each_turn() {
        let row = json!({"timestamp": "2026-12-16T01:00:00Z", "type": "turn_context", "payload": {
            "turn_id": "t1", "cwd": "/repo", "model": "gpt-6.2-sol", "effort": "medium"}});
        let model = Facts {
            model: Some("gpt-6.2-sol".into()),
            ..Facts::default()
        };
        assert_eq!(outcome(Harness::Codex, &row), ParseOutcome::Facts(model));
    }

    #[test]
    fn a_shell_write_is_an_edit_beside_its_command_on_every_harness() {
        let effects = |harness, line: &str| events(harness, line).remove(0).tool_effects;
        let expected = |call: Option<&str>, status| {
            let command = "echo x > /repo/a.rs".to_string();
            [
                ToolEffect::Exec {
                    summary: command,
                    status,
                },
                ToolEffect::Edit {
                    path: "/repo/a.rs".into(),
                    status,
                },
            ]
            .map(|effect| (call.map(str::to_string), effect))
        };

        let claude = r#"{"type":"assistant","cwd":"/repo","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo x > /repo/a.rs"}}]}}"#;
        assert_eq!(
            effects(Harness::Claude, claude),
            expected(Some("t1"), EffectStatus::Attempted)
        );
        let codex = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","command":["/bin/zsh","-lc","echo x > /repo/a.rs"],"cwd":"file:///repo","status":"completed"}}}"#;
        assert_eq!(effects(Harness::Codex, codex), expected(None, EffectStatus::Confirmed));
        let agy = r#"{"step_index":4,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo x > /repo/a.rs"}}]}"#;
        assert_eq!(effects(Harness::Agy, agy), expected(Some("5"), EffectStatus::Attempted));

        // Claude Code and Codex record the directory, so a relative path lands on the same entry.
        for (harness, line) in [(Harness::Claude, claude), (Harness::Codex, codex)] {
            let line = line.replace("> /repo/a.rs", "> a.rs");
            let edit = effects(harness, &line).pop().map(|(_, effect)| effect);
            assert!(
                matches!(edit, Some(ToolEffect::Edit { path, .. }) if path == "/repo/a.rs"),
                "{line}"
            );
        }
    }

    #[test]
    fn agy_fixture_uses_additive_token_accounting() {
        let body = include_str!("../../../tests/fixtures/transcripts/agy_sample.jsonl");
        let rows = parse_all(Harness::Agy, body);
        let events = events(Harness::Agy, body);

        assert_eq!(events.len(), 5);
        assert_eq!(events[0].provenance, Provenance::Human);
        assert_eq!(rows[1].1.usage.as_ref().unwrap().usage.context_tokens, 44_106);
        assert_eq!(events[1].tool_effects.len(), 1);
        assert_eq!(events[2].provenance, Provenance::ToolResult);
        assert_eq!(events[3].provenance, Provenance::System);
        assert_eq!(rows[4].1.usage.as_ref().unwrap().usage.context_tokens, 44_265);
    }

    #[test]
    fn everything_said_in_a_session_is_archived_under_who_said_it() {
        use Provenance::{
            Assistant, CompactSummary, HookInjected, Human, Peer, Reminder, System, ToolResult, Unattributed,
        };

        let check = |harness, cases: &[(Value, Provenance)]| {
            for (row, provenance) in cases {
                let event = parse(harness, row);
                assert!(event.text.contains("words"), "{row}");
                assert_eq!(event.provenance, *provenance, "{row}");
            }
        };
        let blocks = |text: &str| json!([{"type": "text", "text": text}]);

        let user = |origin: &str, content: Value| json!({"type": "user", "origin": {"kind": origin}, "message": {"role": "user", "content": content}});
        let result = |content| {
            let block = json!({"type": "tool_result", "tool_use_id": "t1", "content": content});
            user("human", json!([block]))
        };
        let reply = |content: Value| json!({"type": "assistant", "message": {"role": "assistant", "content": content}});
        check(
            Harness::Claude,
            &[
                (user("human", json!("words")), Human),
                (user("human", blocks("words")), Human),
                (user("peer", blocks("words")), Peer),
                (user("task-notification", blocks("words")), Reminder),
                (user("", blocks("words")), Unattributed),
                (user("human", blocks("<system-reminder>words")), Reminder),
                (user("human", blocks("[ctx] words")), HookInjected),
                (result(json!("words")), ToolResult),
                (result(blocks("words")), ToolResult),
                (reply(json!("words")), Assistant),
                (reply(blocks("words")), Assistant),
            ],
        );

        let item = |payload: Value| json!({"type": "response_item", "payload": payload});
        let message = |role: &str, kind: &str| {
            let metadata = json!({"content_item_kinds": [kind]});
            item(json!({"type": "message", "role": role, "content": blocks("words"),
                "internal_chat_message_metadata_passthrough": metadata}))
        };
        check(
            Harness::Codex,
            &[
                (message("user", "user.text"), Human),
                (message("user", "environments.environment_context"), Reminder),
                (message("developer", "hooks.additional_context"), HookInjected),
                (message("developer", "permissions.instructions"), System),
                (message("assistant", "unknown"), Assistant),
                (item(json!({"type": "agent_message", "content": blocks("words")})), Peer),
            ],
        );

        let step = |source: &str, kind: &str, text: &str| json!({"step_index": 1, "source": source, "type": kind, "content": text});
        check(
            Harness::Agy,
            &[
                (step("USER_EXPLICIT", "USER_INPUT", "words"), Human),
                (step("SYSTEM", "USER_INPUT", "words"), Unattributed),
                (step("MODEL", "PLANNER_RESPONSE", "words"), Assistant),
                (step("MODEL", "GENERIC", "words"), ToolResult),
                (step("SYSTEM", "SYSTEM_MESSAGE", "words"), System),
                (step("SYSTEM", "ERROR_MESSAGE", "words"), System),
                (step("SYSTEM", "SYSTEM_MESSAGE", "[ctx] words"), HookInjected),
                (step("SYSTEM", "CHECKPOINT", "words"), CompactSummary),
            ],
        );
    }

    #[test]
    fn a_reply_is_archived_under_the_first_tool_it_called() {
        let claude = json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": "first", "input": {}},
            {"type": "tool_use", "id": "t2", "name": "second", "input": {}}]}});
        let codex = json!({"type": "response_item", "payload": {"type": "function_call", "name": "first"}});
        let agy = json!({"step_index": 1, "type": "PLANNER_RESPONSE", "tool_calls": [
            {"name": "first", "args": {}}, {"name": "second", "args": {}}]});
        for (harness, row) in [(Harness::Claude, claude), (Harness::Codex, codex), (Harness::Agy, agy)] {
            assert_eq!(parse(harness, &row).tool_name.as_deref(), Some("first"), "{row}");
        }
    }

    #[test]
    fn only_a_compaction_row_ends_claude_s_context() {
        for (subtype, compacts) in [
            ("compact_boundary", true),
            ("microcompact_boundary", true),
            ("informational", false),
        ] {
            let row = json!({"type": "system", "subtype": subtype, "content": "words"});
            assert_eq!(
                parse(Harness::Claude, &row).is_compaction_boundary,
                compacts,
                "{subtype}"
            );
        }
    }

    #[test]
    fn an_image_is_archived_as_one_wherever_claude_attaches_it() {
        let image = json!({"type": "image", "source": {"media_type": "image/png"}});
        for block in [
            image.clone(),
            json!({"type": "tool_result", "tool_use_id": "t1", "content": [image]}),
        ] {
            let row = json!({"type": "user", "message": {"role": "user", "content": [block]}});
            assert_eq!(
                parse(Harness::Claude, &row).payload,
                EventPayload::Image {
                    media_type: Some("image/png".into()),
                }
            );
        }
    }

    #[test]
    fn a_row_that_agy_cut_short_says_so() {
        for (cut_fields, cut) in [(json!(["content"]), true), (json!([]), false)] {
            let row = json!({"step_index": 1, "type": "GENERIC", "content": "words", "truncated_fields": cut_fields});
            let payload = parse(Harness::Agy, &row).payload;
            assert_eq!(matches!(payload, EventPayload::Truncated { .. }), cut, "{row}");
        }
    }

    #[test]
    fn a_reply_counts_when_its_row_leaves_out_a_cache_or_window_size() {
        let agy = json!({"step_index": 1, "type": "PLANNER_RESPONSE", "input_tokens": 900});
        let codex = json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
            "total_token_usage": {"input_tokens": 900}, "last_token_usage": {"input_tokens": 900}}}});
        for (harness, row) in [(Harness::Agy, agy), (Harness::Codex, codex)] {
            let usage = facts(harness, &row).usage.unwrap().usage;
            assert_eq!(usage.context_tokens, 900, "{row}");
        }
    }

    #[test]
    fn a_codex_thread_id_is_the_uuid_that_ends_the_rollout_s_name() {
        let id = "01a2b3c4-d5e6-7f80-9123-456789abcdef";
        for (name, thread_id) in [
            (format!("rollout-2026-12-16T10-00-00-{id}.jsonl"), Some(id)),
            (
                format!("rollout-2026-12-16T10-00-00-{id}_{}.jsonl", id.replace('a', "b")),
                Some(id),
            ),
            ("rollout-2026-12-16-thread-abc.jsonl".into(), None),
            (format!("rollout-{}.jsonl", id.replace('a', "x")), None),
            ("rollout.jsonl".into(), None),
        ] {
            assert_eq!(codex_thread_id(name.as_ref()).as_deref(), thread_id, "{name}");
        }
    }

    #[test]
    fn agy_confirms_a_call_only_when_its_step_finished_without_an_error() {
        use ToolOutcome::{Failed, Succeeded, Unknown};

        for (end, outcome) in [
            (json!({"status": "DONE"}), Succeeded),
            (json!({"status": "DONE", "exit_code": 0}), Succeeded),
            (json!({"status": "DONE", "exit_code": 1}), Failed),
            (json!({"status": "ERROR"}), Failed),
            (json!({"status": "INVALID"}), Failed),
            (json!({"status": "CANCELED"}), Failed),
            (json!({"status": "RUNNING"}), Unknown),
            (json!({"status": "NEW_STATUS"}), Unknown),
            (json!({}), Unknown),
        ] {
            let mut row = json!({"step_index": 5, "type": "GENERIC", "content": "words"});
            row.as_object_mut().unwrap().extend(end.as_object().unwrap().clone());
            let call_id = "5".to_string();
            assert_eq!(
                facts(Harness::Agy, &row).confirmations,
                [ToolConfirmation { call_id, outcome }],
                "{end}"
            );
        }
    }

    #[test]
    fn agy_checkpoint_marks_compaction_boundary() {
        let line = r##"{"step_index":433,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"# Resuming from a compaction\nSummary body."}"##;
        let ev = events(Harness::Agy, line).remove(0);
        assert!(ev.is_compaction_boundary);
        assert_eq!(ev.provenance, Provenance::CompactSummary);
        assert!(ev.text.contains("Resuming from a compaction"));
    }
}
