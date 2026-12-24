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
use thiserror::Error;

pub use codex::codex_thread_id;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("invalid JSONL record: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolConfirmation {
    pub call_id: String,
    pub is_error: bool,
}

/// What a row holds, before its text is redacted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventPayload {
    Text {
        text: String,
    },
    Image {
        media_type: Option<String>,
    },
    Truncated {
        preview: String,
        original_bytes: Option<u64>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedEvent {
    pub provenance: Provenance,
    pub payload: EventPayload,
    pub text_for_index: String,
    pub tool_name: Option<String>,
    pub tool_call_ids: Vec<String>,
    pub tool_effects: Vec<(Option<String>, ToolEffect)>,
    pub confirmations: Vec<ToolConfirmation>,
    pub is_compaction_boundary: bool,
    pub model: Option<String>,
    pub usage: Option<ReplyUsage>,
    pub context_window: Option<u64>,
}

/// Version of what `parse_line` extracts per harness. Raise a harness's version when its parser
/// changes, so archives indexed by the old one are rebuilt.
pub fn parser_version(harness: Harness) -> u32 {
    match harness {
        Harness::Claude => 3,
        Harness::Codex => 4,
        Harness::Agy => 3,
    }
}

/// Pure line parser dispatching by harness. Returns `Ok(None)` for bookkeeping lines.
pub fn parse_line(harness: Harness, line: &str) -> Result<Option<ParsedEvent>, ParseError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match harness {
        Harness::Claude => claude::parse_claude_line(trimmed),
        Harness::Codex => codex::parse_codex_line(trimmed),
        Harness::Agy => agy::parse_agy_line(trimmed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::EffectStatus;
    use serde_json::{Value, json};

    fn parse(harness: Harness, row: &Value) -> ParsedEvent {
        parse_line(harness, &row.to_string()).unwrap().unwrap()
    }

    #[test]
    fn claude_fixture_distinguishes_human_peer_compact_and_skips_bookkeeping() {
        let body = include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl");
        let events: Vec<ParsedEvent> = body
            .lines()
            .filter_map(|l| parse_line(Harness::Claude, l).unwrap())
            .collect();

        // 7 lines total; last line is data-flow-records (skipped) -> 6 events.
        assert_eq!(events.len(), 6);
        let humans: Vec<_> = events.iter().filter(|e| e.provenance == Provenance::Human).collect();
        assert_eq!(humans.len(), 1);
        assert!(humans[0].text_for_index.contains("src/auth/token.rs"));

        assert_eq!(events[1].provenance, Provenance::Assistant);
        assert_eq!(events[1].usage.as_ref().unwrap().usage.context_tokens, 19_200);
        assert_eq!(events[1].tool_effects.len(), 1);
        assert_eq!(events[2].provenance, Provenance::ToolResult);
        assert_eq!(events[2].confirmations.len(), 1);
        assert_eq!(events[2].confirmations[0].call_id, "toolu_01read");
        assert!(events[3].is_compaction_boundary);
        assert_eq!(events[4].provenance, Provenance::CompactSummary);
        assert_eq!(events[5].provenance, Provenance::Peer);
    }

    #[test]
    fn codex_fixture_normalizes_usage_and_compaction() {
        let body = include_str!("../../../tests/fixtures/transcripts/codex_sample.jsonl");
        let events: Vec<ParsedEvent> = body
            .lines()
            .filter_map(|l| parse_line(Harness::Codex, l).unwrap())
            .collect();

        // session_meta skipped -> 7 events.
        assert_eq!(events.len(), 7);
        assert_eq!(events[0].provenance, Provenance::Reminder);
        assert_eq!(events[1].provenance, Provenance::Human);
        assert_eq!(events[2].tool_name.as_deref(), Some("read_file"));
        assert_eq!(events[3].provenance, Provenance::ToolResult);
        assert_eq!(events[4].usage.as_ref().unwrap().usage.context_tokens, 42_000);
        assert_eq!(events[4].context_window, Some(200_000));
        assert_eq!(events[5].provenance, Provenance::Peer);
        assert!(events[6].is_compaction_boundary);
    }

    #[test]
    fn codex_effects_come_from_what_its_scripts_ran() {
        let effects: Vec<ToolEffect> = include_str!("../../../tests/fixtures/transcripts/codex_script_tools.jsonl")
            .lines()
            .filter_map(|l| parse_line(Harness::Codex, l).unwrap())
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
        let line = r#"{"timestamp":"2026-12-16T01:00:00Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/repo","model":"gpt-6.2-sol","effort":"medium"}}"#;
        let event = parse_line(Harness::Codex, line).unwrap().unwrap();
        assert_eq!(event.model.as_deref(), Some("gpt-6.2-sol"));
        assert!(event.text_for_index.is_empty());
    }

    #[test]
    fn a_shell_write_is_an_edit_beside_its_command_on_every_harness() {
        let effects = |harness, line: &str| parse_line(harness, line).unwrap().unwrap().tool_effects;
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
        let events: Vec<ParsedEvent> = body
            .lines()
            .filter_map(|l| parse_line(Harness::Agy, l).unwrap())
            .collect();

        assert_eq!(events.len(), 5);
        assert_eq!(events[0].provenance, Provenance::Human);
        assert_eq!(events[1].usage.as_ref().unwrap().usage.context_tokens, 44_106);
        assert_eq!(events[1].tool_effects.len(), 1);
        assert_eq!(events[2].provenance, Provenance::ToolResult);
        assert_eq!(events[3].provenance, Provenance::System);
        assert_eq!(events[4].usage.as_ref().unwrap().usage.context_tokens, 44_265);
    }

    #[test]
    fn everything_said_in_a_session_is_archived_under_who_said_it() {
        use Provenance::{
            Assistant, CompactSummary, HookInjected, Human, Peer, Reminder, System, ToolResult, Unattributed,
        };

        let check = |harness, cases: &[(Value, Provenance)]| {
            for (row, provenance) in cases {
                let event = parse(harness, row);
                assert!(event.text_for_index.contains("words"), "{row}");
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
            let usage = parse(harness, &row).usage.unwrap().usage;
            assert_eq!(usage.context_tokens, 900, "{row}");
        }
    }

    #[test]
    fn a_codex_thread_id_is_the_uuid_that_ends_the_rollout_s_name() {
        let id = "01a2b3c4-d5e6-7f80-9123-456789abcdef";
        for (name, thread_id) in [
            (format!("rollout-2026-12-16T10-00-00-{id}.jsonl"), Some(id)),
            ("rollout-2026-12-16-thread-abc.jsonl".into(), None),
            (format!("rollout-{}.jsonl", id.replace('a', "x")), None),
            ("rollout.jsonl".into(), None),
        ] {
            assert_eq!(codex_thread_id(name.as_ref()).as_deref(), thread_id, "{name}");
        }
    }

    #[test]
    fn agy_confirms_a_call_only_when_its_step_finished_without_an_error() {
        let is_error = |outcome: Value| {
            let mut row = json!({"step_index": 5, "type": "GENERIC", "content": "words"});
            row.as_object_mut()
                .unwrap()
                .extend(outcome.as_object().unwrap().clone());
            let confirmations = parse(Harness::Agy, &row).confirmations;
            assert!(confirmations.iter().all(|c| c.call_id == "5"), "{row}");
            confirmations.iter().map(|c| c.is_error).collect::<Vec<_>>()
        };
        for done in [json!({"status": "DONE"}), json!({"status": "DONE", "exit_code": 0})] {
            assert_eq!(is_error(done.clone()), [false], "{done}");
        }
        for failed in [
            json!({"status": "DONE", "exit_code": 1}),
            json!({"status": "ERROR"}),
            json!({"status": "INVALID"}),
            json!({"status": "CANCELED"}),
        ] {
            assert_eq!(is_error(failed.clone()), [true], "{failed}");
        }
        for unfinished in [json!({"status": "RUNNING"}), json!({"status": "NEW_STATUS"}), json!({})] {
            assert!(is_error(unfinished.clone()).is_empty(), "{unfinished}");
        }
    }

    #[test]
    fn agy_checkpoint_marks_compaction_boundary() {
        let line = r##"{"step_index":433,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"# Resuming from a compaction\nSummary body."}"##;
        let ev = parse_line(Harness::Agy, line).unwrap().unwrap();
        assert!(ev.is_compaction_boundary);
        assert_eq!(ev.provenance, Provenance::CompactSummary);
        assert!(ev.text_for_index.contains("Resuming from a compaction"));
    }
}
