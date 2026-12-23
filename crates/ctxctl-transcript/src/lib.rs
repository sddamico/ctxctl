//! Pure per-harness transcript parsers emitting normalized `ctxctl-domain` events and `ToolEffect`s.
//! Hook I/O and filesystem storage do not belong here.

#![deny(clippy::print_stdout, reason = "`ctxctl mcp` and the hooks answer on stdout")]

mod agy;
mod claude;
mod codex;

use ctxctl_domain::{EventPayload, Harness, Provenance, ReplyUsage, ToolEffect};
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
        Harness::Claude | Harness::Agy => 1,
        Harness::Codex => 2,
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

    #[test]
    fn claude_fixture_distinguishes_human_peer_compact_and_skips_bookkeeping() {
        let body = include_str!("../../../tests/fixtures/claude_sample.jsonl");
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
    fn codex_fixture_normalizes_usage_effects_and_compaction() {
        let body = include_str!("../../../tests/fixtures/codex_sample.jsonl");
        let events: Vec<ParsedEvent> = body
            .lines()
            .filter_map(|l| parse_line(Harness::Codex, l).unwrap())
            .collect();

        // session_meta skipped -> 5 events.
        assert_eq!(events.len(), 5);
        assert_eq!(events[0].provenance, Provenance::Human);
        assert_eq!(events[1].tool_effects.len(), 1);
        assert!(matches!(
            &events[1].tool_effects[0].1,
            ToolEffect::Read {
                path,
                status: EffectStatus::Attempted
            } if path == "src/client.rs"
        ));
        assert_eq!(events[2].provenance, Provenance::ToolResult);
        assert_eq!(events[2].confirmations[0].call_id, "call_01");
        assert_eq!(events[3].usage.as_ref().unwrap().usage.context_tokens, 42_000);
        assert_eq!(events[3].context_window, Some(200_000));
        assert!(events[4].is_compaction_boundary);
    }

    #[test]
    fn codex_effects_come_from_what_its_scripts_ran() {
        let effects: Vec<ToolEffect> = include_str!("../../../tests/fixtures/codex_script_tools.jsonl")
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
    fn agy_fixture_uses_additive_token_accounting() {
        let body = include_str!("../../../tests/fixtures/agy_sample.jsonl");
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
    fn agy_checkpoint_marks_compaction_boundary() {
        let line = r##"{"step_index":433,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"# Resuming from a compaction\nSummary body."}"##;
        let ev = parse_line(Harness::Agy, line).unwrap().unwrap();
        assert!(ev.is_compaction_boundary);
        assert_eq!(ev.provenance, Provenance::CompactSummary);
        assert!(ev.text_for_index.contains("Resuming from a compaction"));
    }
}
