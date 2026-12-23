use serde::{Deserialize, Serialize};

use crate::{ArtifactTrail, CheckpointError, EventSeq, PolicyLimits, Provenance, RedactedText, WorkspaceSnapshot};

pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;
const PER_QUOTE_MAX_CHARS: usize = 2_000;
const QUOTE_EDGE_CHARS: usize = 300;

/// Verified human instruction eligible for verbatim preservation in a Checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HumanQuote {
    pub seq: EventSeq,
    pub text: RedactedText,
}

/// Explicitly cited event pinned by `cite_ids`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitedEvent {
    pub seq: EventSeq,
    pub provenance: Provenance,
    pub text: RedactedText,
}

#[derive(Clone, Debug)]
pub struct CheckpointInput {
    pub handoff: String,
    pub archive_start: EventSeq,
    pub archive_end: EventSeq,
    pub artifact_trail: ArtifactTrail,
    pub human_quotes: Vec<HumanQuote>,
    pub cited_events: Vec<CitedEvent>,
    pub workspace_snapshot: Option<WorkspaceSnapshot>,
}

/// Result of compiling a checkpoint for the `clear-*` arms of `ctxctl-eval`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckpointOutcome {
    Committed {
        schema_version: u32,
        checkpoint: String,
        archive_start: EventSeq,
        archive_end: EventSeq,
        char_len: usize,
        evicted_quote_count: usize,
    },
    Rejected {
        error: String,
    },
}

/// Compile a complete, size-bounded Checkpoint payload with deterministic quote eviction.
pub fn build_checkpoint(input: &CheckpointInput, limits: PolicyLimits) -> Result<CheckpointOutcome, CheckpointError> {
    let max_chars = limits.checkpoint_max_chars;

    let mut core = String::new();
    core.push_str("## Handoff\n\n");
    core.push_str(input.handoff.trim());
    core.push_str("\n\n");

    if !input.artifact_trail.entries.is_empty() {
        core.push_str("## Session Artifact Trail\n");
        for line in input.artifact_trail.render_lines(60, 30, 10) {
            core.push_str(&line);
            core.push('\n');
        }
        core.push('\n');
    }

    if let Some(ws) = &input.workspace_snapshot {
        core.push_str("## Workspace Snapshot (shared checkout, not attributed to this session)\n");
        core.push_str(&render_workspace(ws));
        core.push_str("\n\n");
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
    let Some(mut remaining) = max_chars.checked_sub(min_chars) else {
        return Err(CheckpointError::BudgetExceeded {
            projected_chars: min_chars,
            max_chars,
        });
    };
    let mut sections = String::new();

    // 1. Pinned citations come first.
    if !input.cited_events.is_empty() && remaining > 40 {
        let mut block = String::from("## Cited Events\n");
        let mut added = false;
        for c in &input.cited_events {
            let body = compact_quote(&c.text, c.seq, PER_QUOTE_MAX_CHARS);
            let entry = format!("- [evt_{:04} ({})] {}\n", c.seq.0, c.provenance.as_str(), body);
            let len = entry.chars().count();
            if len.saturating_add(block.chars().count()) < remaining {
                block.push_str(&entry);
                added = true;
            }
        }
        if added {
            block.push('\n');
            remaining = remaining.saturating_sub(block.chars().count());
            sections.push_str(&block);
        }
    }

    // 2. Human instructions preserved verbatim (newest prioritized; oldest evicted to 1-line pointer).
    let mut evicted_quote_count = 0usize;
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
                evicted_quote_count = evicted_quote_count.saturating_add(1);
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

    let checkpoint = format!("{core}{sections}{footer}");
    let char_len = checkpoint.chars().count();
    if char_len > max_chars {
        return Err(CheckpointError::BudgetExceeded {
            projected_chars: char_len,
            max_chars,
        });
    }

    Ok(CheckpointOutcome::Committed {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        checkpoint,
        archive_start: input.archive_start,
        archive_end: input.archive_end,
        char_len,
        evicted_quote_count,
    })
}

fn compact_quote(text: &RedactedText, seq: EventSeq, max_chars: usize) -> String {
    if text.char_len() <= max_chars {
        return text.as_str().replace('\n', " ");
    }
    let (head, _) = text.slice_chars(0, QUOTE_EDGE_CHARS);
    let tail_start = text.char_len().saturating_sub(QUOTE_EDGE_CHARS);
    let (tail, _) = text.slice_chars(tail_start, QUOTE_EDGE_CHARS);
    format!(
        "{} [... omitted; context_read({}) ...] {}",
        head.replace('\n', " "),
        seq.0,
        tail.replace('\n', " ")
    )
}

fn render_workspace(ws: &WorkspaceSnapshot) -> String {
    match ws {
        WorkspaceSnapshot::Clean { branch, head } => {
            format!("clean ({} @ {head})", branch.as_deref().unwrap_or("unknown"))
        }
        WorkspaceSnapshot::Dirty {
            branch,
            head,
            changed_paths,
        } => format!(
            "dirty ({} @ {head}, {} changed)",
            branch.as_deref().unwrap_or("unknown"),
            changed_paths.len()
        ),
        WorkspaceSnapshot::Detached { head, dirty } => format!("detached @ {head} (dirty={dirty})"),
        WorkspaceSnapshot::OperationInProgress { operation } => format!("git {operation} in progress"),
        WorkspaceSnapshot::NotARepo => "not a git repo".into(),
        WorkspaceSnapshot::Unavailable { reason } => format!("unavailable ({reason})"),
    }
}

/// Predeclared numeric Stage 1 / Stage 2 decision gates committed before opening held-out data.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalGates {
    pub stage1_min_recall_gain_pp: f64,
    pub stage1_min_identifier_acc_pct: f64,
    pub stage2_min_k3_recall_gain_pp: f64,
    pub stage2_max_trail_regression_pp: f64,
    pub stage2_require_cost_le_baseline: bool,
}

impl Default for EvalGates {
    fn default() -> Self {
        Self {
            stage1_min_recall_gain_pp: 10.0,
            stage1_min_identifier_acc_pct: 90.0,
            stage2_min_k3_recall_gain_pp: 5.0,
            stage2_max_trail_regression_pp: 2.0,
            stage2_require_cost_le_baseline: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateDecision {
    Go,
    NoGo,
    Inconclusive,
}

impl EvalGates {
    pub fn evaluate_stage1(&self, recall_gain_pp: f64, identifier_acc_pct: f64) -> GateDecision {
        if recall_gain_pp >= self.stage1_min_recall_gain_pp && identifier_acc_pct >= self.stage1_min_identifier_acc_pct
        {
            GateDecision::Go
        } else {
            GateDecision::NoGo
        }
    }

    pub fn evaluate_stage2(
        &self,
        k3_recall_gain_pp: f64,
        k3_ci_low_pp: f64,
        trail_diff_pp: f64,
        cost_ratio: f64,
    ) -> GateDecision {
        let cost_ok = !self.stage2_require_cost_le_baseline || cost_ratio <= 1.0;
        let trail_ok = trail_diff_pp >= -self.stage2_max_trail_regression_pp;
        if k3_recall_gain_pp >= self.stage2_min_k3_recall_gain_pp && k3_ci_low_pp > 0.0 && trail_ok && cost_ok {
            GateDecision::Go
        } else if k3_recall_gain_pp >= self.stage2_min_k3_recall_gain_pp && k3_ci_low_pp <= 0.0 && trail_ok && cost_ok {
            GateDecision::Inconclusive
        } else {
            GateDecision::NoGo
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EffectStatus, Redactor, ToolEffect};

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
            cited_events: vec![],
            workspace_snapshot: None,
        };
        let out = build_checkpoint(&input, PolicyLimits::default()).unwrap();
        match out {
            CheckpointOutcome::Committed {
                checkpoint,
                char_len,
                evicted_quote_count,
                ..
            } => {
                assert!(char_len <= 40_000);
                assert!(evicted_quote_count > 0);
                // Newest quote (#30) survives verbatim while oldest (#1) is evicted.
                assert!(checkpoint.contains("prompt #30"));
                assert!(checkpoint.contains("evt_0001] (evicted for budget"));
            }
            CheckpointOutcome::Rejected { .. } => panic!("expected committed"),
        }
    }

    #[test]
    fn oversized_handoff_alone_is_rejected_before_commit() {
        let input = CheckpointInput {
            handoff: "a".repeat(41_000),
            archive_start: EventSeq(1),
            archive_end: EventSeq(10),
            artifact_trail: ArtifactTrail::default(),
            human_quotes: vec![],
            cited_events: vec![],
            workspace_snapshot: None,
        };
        let err = build_checkpoint(&input, PolicyLimits::default()).unwrap_err();
        assert!(matches!(err, CheckpointError::BudgetExceeded { .. }));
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
            cited_events: vec![],
            workspace_snapshot: None,
        };
        let out = build_checkpoint(&input, PolicyLimits::default()).unwrap();
        match out {
            CheckpointOutcome::Committed {
                checkpoint, char_len, ..
            } => {
                assert!(char_len < 10_000);
                assert!(checkpoint.contains("src/critical_fix.rs"));
            }
            CheckpointOutcome::Rejected { .. } => panic!("expected committed"),
        }
    }

    #[test]
    fn eval_gates_distinguish_go_inconclusive_and_nogo() {
        let g = EvalGates::default();
        assert_eq!(g.evaluate_stage1(12.0, 92.0), GateDecision::Go);
        assert_eq!(g.evaluate_stage1(8.0, 95.0), GateDecision::NoGo);
        assert_eq!(g.evaluate_stage2(6.5, 1.2, -0.5, 0.98), GateDecision::Go);
        assert_eq!(g.evaluate_stage2(6.5, -0.4, 0.0, 0.98), GateDecision::Inconclusive);
        assert_eq!(g.evaluate_stage2(6.5, 1.2, -3.5, 0.98), GateDecision::NoGo);
        assert_eq!(g.evaluate_stage2(6.5, 1.2, 0.0, 1.15), GateDecision::NoGo);
    }
}
