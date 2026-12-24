use ctxctl_domain::{ArtifactTrail, EventSeq, HumanQuote, RedactedText};
use ctxctl_render::trail_lines;

/// Below the 50,000 characters at which Claude Code saves a tool's result to a file.
const MAX_CHARS: usize = 40_000;
const TRIMMED_HANDOFF_CHARS: usize = 12_000;
const PER_QUOTE_MAX_CHARS: usize = 2_000;
const QUOTE_EDGE_CHARS: usize = 300;

#[derive(Clone, Debug)]
pub struct CheckpointInput {
    pub handoff: String,
    pub archive_start: EventSeq,
    pub archive_end: EventSeq,
    pub artifact_trail: ArtifactTrail,
    pub human_quotes: Vec<HumanQuote>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckpointError {
    /// The handoff and the trail alone are over the limit.
    BudgetExceeded,
}

/// Compiles the text that stands in for a session's history in the `clear-*` arms. When the human's
/// instructions don't all fit, the oldest give way to pointers into the archive.
pub fn build_checkpoint(input: &CheckpointInput) -> Result<String, CheckpointError> {
    let mut core = String::new();
    core.push_str("## Handoff\n\n");
    core.push_str(input.handoff.trim());
    core.push_str("\n\n");

    if !input.artifact_trail.entries.is_empty() {
        core.push_str("## Session Artifact Trail\n");
        for line in trail_lines(&input.artifact_trail, 60, 30, 10) {
            core.push_str(&line);
            core.push('\n');
        }
        core.push('\n');
    }

    let footer = format!(
        "[archived events evt_{:04}..evt_{:04} — retrieve exact details with context_search / context_read]",
        input.archive_start.0, input.archive_end.0
    );

    let min_chars = core
        .chars()
        .count()
        .saturating_add(footer.chars().count())
        .saturating_add(2);
    let Some(remaining) = MAX_CHARS.checked_sub(min_chars) else {
        return Err(CheckpointError::BudgetExceeded);
    };
    let mut sections = String::new();

    if !input.human_quotes.is_empty() && remaining > 40 {
        let header = "## Human Instructions (verbatim)\n";
        let mut budget = remaining.saturating_sub(header.chars().count().saturating_add(1));
        let mut kept_rev: Vec<String> = Vec::new();
        for q in input.human_quotes.iter().rev() {
            let body = compact_quote(&q.text, q.seq, PER_QUOTE_MAX_CHARS);
            let full_entry = format!("- [evt_{:04}] {}\n", q.seq.0, body);
            let full_len = full_entry.chars().count();
            if let Some(left) = budget.checked_sub(full_len) {
                budget = left;
                kept_rev.push(full_entry);
            } else {
                let stub = format!(
                    "- [evt_{:04}] (evicted for budget; retrieve with context_read({}))\n",
                    q.seq.0, q.seq.0
                );
                let stub_len = stub.chars().count();
                if let Some(left) = budget.checked_sub(stub_len) {
                    budget = left;
                    kept_rev.push(stub);
                }
            }
        }
        if !kept_rev.is_empty() {
            kept_rev.reverse();
            sections.push_str(header);
            for line in kept_rev {
                sections.push_str(&line);
            }
            sections.push('\n');
        }
    }

    Ok(format!("{core}{sections}{footer}"))
}

/// `build_checkpoint`, trying once more with the start of the handoff if all of it doesn't fit.
pub fn build_checkpoint_within_limit(input: CheckpointInput) -> Result<String, CheckpointError> {
    build_checkpoint(&input).or_else(|CheckpointError::BudgetExceeded| {
        build_checkpoint(&CheckpointInput {
            handoff: input.handoff.chars().take(TRIMMED_HANDOFF_CHARS).collect(),
            ..input
        })
    })
}

fn compact_quote(text: &RedactedText, seq: EventSeq, max_chars: usize) -> String {
    if text.char_len() <= max_chars {
        return text.on_one_line().into_inner();
    }
    let (head, _) = text.slice_chars(0, QUOTE_EDGE_CHARS);
    let tail_start = text.char_len().saturating_sub(QUOTE_EDGE_CHARS);
    let (tail, _) = text.slice_chars(tail_start, QUOTE_EDGE_CHARS);
    format!(
        "{} [... omitted; context_read({}) ...] {}",
        head.on_one_line().as_str(),
        seq.0,
        tail.on_one_line().as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::{EffectStatus, Redactor, ToolEffect};

    #[test]
    fn checkpoint_enforces_40k_hard_cap_and_evicts_oldest_human_quotes_first() {
        let redactor = Redactor;
        let quotes: Vec<HumanQuote> = (1..=30)
            .map(|i| HumanQuote {
                seq: EventSeq(i),
                text: redactor.redact(&format!("prompt #{i} {}", "x".repeat(1_800))),
            })
            .collect();
        let input = CheckpointInput {
            handoff: "Goal: fix auth refresh".into(),
            archive_start: EventSeq(1),
            archive_end: EventSeq(50),
            artifact_trail: ArtifactTrail::fold([ToolEffect::Edit {
                path: "src/auth.rs".into(),
                status: EffectStatus::Confirmed,
            }]),
            human_quotes: quotes,
        };
        let checkpoint = build_checkpoint(&input).unwrap();
        assert!(checkpoint.chars().count() <= MAX_CHARS);
        // Newest quote (#30) survives verbatim while oldest (#1) is evicted.
        assert!(checkpoint.contains("prompt #30"));
        assert!(checkpoint.contains("evt_0001] (evicted for budget"));
    }

    #[test]
    fn oversized_handoff_alone_is_rejected_before_commit() {
        let input = CheckpointInput {
            handoff: "a".repeat(41_000),
            archive_start: EventSeq(1),
            archive_end: EventSeq(10),
            artifact_trail: ArtifactTrail::default(),
            human_quotes: vec![],
        };
        assert_eq!(build_checkpoint(&input), Err(CheckpointError::BudgetExceeded));
    }

    #[test]
    fn a_long_handoff_is_cut_to_fit_but_a_trail_over_the_limit_leaves_no_checkpoint() {
        let long_handoff = CheckpointInput {
            handoff: "a".repeat(41_000),
            archive_start: EventSeq(1),
            archive_end: EventSeq(10),
            artifact_trail: ArtifactTrail::default(),
            human_quotes: vec![],
        };
        assert!(build_checkpoint_within_limit(long_handoff.clone()).is_ok());

        let long_trail = CheckpointInput {
            artifact_trail: ArtifactTrail::fold((0..60).map(|i| ToolEffect::Edit {
                path: format!("{}/{i}.rs", "d".repeat(700)),
                status: EffectStatus::Confirmed,
            })),
            ..long_handoff
        };
        assert_eq!(
            build_checkpoint_within_limit(long_trail),
            Err(CheckpointError::BudgetExceeded)
        );
    }

    #[test]
    fn large_trail_deduplicates_and_prioritizes_mutations_under_budget() {
        let mut effects: Vec<ToolEffect> = (0..300)
            .map(|i| ToolEffect::Read {
                path: format!("src/read_{}.rs", i % 50),
                status: EffectStatus::Confirmed,
            })
            .collect();
        for i in 0..200 {
            effects.push(ToolEffect::Exec {
                summary: format!("cargo test case_{i}"),
                status: EffectStatus::Confirmed,
            });
        }
        effects.push(ToolEffect::Edit {
            path: "src/critical_fix.rs".into(),
            status: EffectStatus::Confirmed,
        });
        let trail = ArtifactTrail::fold(effects);
        let input = CheckpointInput {
            handoff: "Goal: ship fix".into(),
            archive_start: EventSeq(1),
            archive_end: EventSeq(10_000),
            artifact_trail: trail,
            human_quotes: vec![],
        };
        let checkpoint = build_checkpoint(&input).unwrap();
        assert!(checkpoint.chars().count() < 10_000);
        assert!(checkpoint.contains("src/critical_fix.rs"));
    }
}
