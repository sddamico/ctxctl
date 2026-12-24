#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

pub mod archive;
pub mod checkpoint;
pub mod redaction;
pub mod usage;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use archive::{
    InspectDetail, InspectEventItem, InspectReport, ReadCursor, ReadPage, SearchHit, SearchMode, SearchQuery,
};
pub use checkpoint::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointInput, CheckpointOutcome, CitedEvent, EvalGates, GateDecision, HumanQuote,
    build_checkpoint,
};
pub use redaction::{REDACTED_MARKER, REDACTOR_VERSION, RedactedText, Redactor};
pub use usage::{CompactionLimit, MeterSnapshot, ModelCatalog, ModelSpec, ReplyUsage, SessionUsage, UsageSnapshot};

/// Harness that owns a session transcript and lifecycle hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Agy,
}

impl Harness {
    pub fn as_str(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Agy => "agy",
        }
    }
}

/// Globally unique session identifier scoped by harness.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionKey {
    Claude {
        session_id: String,
        agent_id: Option<String>,
    },
    Codex {
        thread_id: String,
    },
    Agy {
        conversation_id: String,
    },
}

impl SessionKey {
    pub fn harness(&self) -> Harness {
        match self {
            SessionKey::Claude { .. } => Harness::Claude,
            SessionKey::Codex { .. } => Harness::Codex,
            SessionKey::Agy { .. } => Harness::Agy,
        }
    }

    /// Stable canonical string key used in `registry.db` and for deriving the per-session DB filename.
    pub fn canonical_id(&self) -> String {
        match self {
            SessionKey::Claude { session_id, agent_id } => match agent_id {
                Some(agent) => format!("claude:{session_id}:{agent}"),
                None => format!("claude:{session_id}"),
            },
            SessionKey::Codex { thread_id } => format!("codex:{thread_id}"),
            SessionKey::Agy { conversation_id } => format!("agy:{conversation_id}"),
        }
    }
}

/// Monotonic 1-based sequence number for an event inside one session archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EventSeq(pub u64);

/// Authoritative provenance of a SourceEvent.
/// Only an explicit human origin becomes `Human`, and only `Human` is quoted as a user instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    Human,
    Assistant,
    ToolResult,
    System,
    Reminder,
    HookInjected,
    CompactSummary,
    Checkpoint,
    Peer,
    Unattributed,
}

impl Provenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Provenance::Human => "human",
            Provenance::Assistant => "assistant",
            Provenance::ToolResult => "tool_result",
            Provenance::System => "system",
            Provenance::Reminder => "reminder",
            Provenance::HookInjected => "hook_injected",
            Provenance::CompactSummary => "compact_summary",
            Provenance::Checkpoint => "checkpoint",
            Provenance::Peer => "peer",
            Provenance::Unattributed => "unattributed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "human" => Some(Provenance::Human),
            "assistant" => Some(Provenance::Assistant),
            "tool_result" => Some(Provenance::ToolResult),
            "system" => Some(Provenance::System),
            "reminder" => Some(Provenance::Reminder),
            "hook_injected" => Some(Provenance::HookInjected),
            "compact_summary" => Some(Provenance::CompactSummary),
            "checkpoint" => Some(Provenance::Checkpoint),
            "peer" => Some(Provenance::Peer),
            "unattributed" => Some(Provenance::Unattributed),
            _ => None,
        }
    }
}

/// Discriminated payload kind returned by `context_read`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventPayload {
    Text {
        text: String,
    },
    Image {
        media_type: Option<String>,
        description: Option<String>,
    },
    Binary {
        media_type: Option<String>,
        byte_len: Option<u64>,
    },
    Truncated {
        preview: String,
        original_bytes: Option<u64>,
    },
    Unknown {
        raw_kind: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    Attempted,
    Confirmed,
}

/// Harness-neutral workspace action extracted inside `ctxctl-transcript`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolEffect {
    Read { path: String, status: EffectStatus },
    Edit { path: String, status: EffectStatus },
    Create { path: String, status: EffectStatus },
    Exec { summary: String, status: EffectStatus },
}

impl ToolEffect {
    /// Hides secrets, then shortens a command. The other order can cut a secret too short to recognize.
    pub fn redacted(self, redactor: Redactor) -> Self {
        const MAX_SUMMARY_CHARS: usize = 120;

        let hide = |text: String| redactor.redact(&text).into_inner();
        match self {
            Self::Read { path, status } => Self::Read {
                path: hide(path),
                status,
            },
            Self::Edit { path, status } => Self::Edit {
                path: hide(path),
                status,
            },
            Self::Create { path, status } => Self::Create {
                path: hide(path),
                status,
            },
            Self::Exec { summary, status } => Self::Exec {
                summary: hide(summary).chars().take(MAX_SUMMARY_CHARS).collect(),
                status,
            },
        }
    }

    pub fn is_mutation(&self) -> bool {
        matches!(self, Self::Create { .. } | Self::Edit { .. })
    }

    pub fn render_line(&self) -> String {
        match self {
            Self::Read { path, status } => format!("read ({status:?}) {path}"),
            Self::Edit { path, status } => format!("edit ({status:?}) {path}"),
            Self::Create { path, status } => format!("create ({status:?}) {path}"),
            Self::Exec { summary, status } => format!("exec ({status:?}) {summary}"),
        }
    }
}

/// Counts of trail entries omitted when an `ArtifactTrail` is bounded for prompt or MCP output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrailOmitted {
    pub mutations: usize,
    pub reads: usize,
    pub execs: usize,
}

impl TrailOmitted {
    pub fn is_empty(self) -> bool {
        self.mutations == 0 && self.reads == 0 && self.execs == 0
    }

    fn plus(self, other: Self) -> Self {
        Self {
            mutations: self.mutations.saturating_add(other.mutations),
            reads: self.reads.saturating_add(other.reads),
            execs: self.execs.saturating_add(other.execs),
        }
    }
}

/// Pure session-scoped fold of `ToolEffect`s up to a `ReadCutoff`.
/// Never merged with shared-checkout `WorkspaceSnapshot` state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactTrail {
    pub entries: Vec<ToolEffect>,
}

impl ArtifactTrail {
    /// Pure session-scoped fold, ordered by most recent touch. Each file changed, file read and
    /// command gets one entry: a `Confirmed` effect wins over an attempt, then `Create` over `Edit`.
    pub fn fold(effects: impl IntoIterator<Item = ToolEffect>) -> Self {
        let mut entries: Vec<ToolEffect> = Vec::new();
        for eff in effects {
            let earlier = entries.iter().rposition(|e| same_effect_target(e, &eff));
            let entry = match earlier.map(|at| entries.remove(at)) {
                Some(earlier) if effect_rank(&earlier) > effect_rank(&eff) => earlier,
                _ => eff,
            };
            entries.push(entry);
        }
        Self { entries }
    }

    /// Return a mutation-prioritized trail of the latest effects (Create/Edit first, then Reads and Execs)
    /// so neither checkpoints nor `context_inspect(detail="trail")` blow up tool-output limits.
    pub fn bounded(&self, max_mutations: usize, max_reads: usize, max_execs: usize) -> (Self, TrailOmitted) {
        let mut mutations = Vec::new();
        let mut reads = Vec::new();
        let mut execs = Vec::new();
        for eff in &self.entries {
            match eff {
                ToolEffect::Create { .. } | ToolEffect::Edit { .. } => mutations.push(eff.clone()),
                ToolEffect::Read { .. } => reads.push(eff.clone()),
                ToolEffect::Exec { .. } => execs.push(eff.clone()),
            }
        }

        let omitted = TrailOmitted {
            mutations: mutations.len().saturating_sub(max_mutations),
            reads: reads.len().saturating_sub(max_reads),
            execs: execs.len().saturating_sub(max_execs),
        };

        let entries = mutations
            .into_iter()
            .skip(omitted.mutations)
            .chain(reads.into_iter().skip(omitted.reads))
            .chain(execs.into_iter().skip(omitted.execs))
            .collect();

        (Self { entries }, omitted)
    }

    /// Keep the latest entries whose `cost` adds up to at most `budget`: file changes first, then reads, then execs.
    pub fn bounded_by_cost(&self, mut budget: usize, cost: impl Fn(&ToolEffect) -> usize) -> (Self, TrailOmitted) {
        let mut fitting = |kind: fn(&ToolEffect) -> bool| self.count_fitting(&mut budget, kind, &cost);
        let mutations = fitting(ToolEffect::is_mutation);
        let reads = fitting(|eff| matches!(eff, ToolEffect::Read { .. }));
        let execs = fitting(|eff| matches!(eff, ToolEffect::Exec { .. }));
        self.bounded(mutations, reads, execs)
    }

    /// Count the latest entries of a kind that fit in `budget`, and take their cost from it. The first
    /// that doesn't fit uses up the rest, so nothing less important takes its place.
    fn count_fitting(
        &self,
        budget: &mut usize,
        kind: fn(&ToolEffect) -> bool,
        cost: impl Fn(&ToolEffect) -> usize,
    ) -> usize {
        self.entries
            .iter()
            .rev()
            .filter(|eff| kind(eff))
            .take_while(|eff| {
                let rest = budget.checked_sub(cost(eff));
                *budget = rest.unwrap_or(0);
                rest.is_some()
            })
            .count()
    }

    /// Render as many of the latest file changes as fit in `max_bytes` alongside the latest reads and execs.
    pub fn render_within(&self, max_bytes: usize, max_reads: usize, max_execs: usize) -> Vec<String> {
        let line_bytes = |line: &str| line.len().saturating_add(1);
        let without_mutations = self.render_lines(0, max_reads, max_execs);
        let mut left = max_bytes.saturating_sub(without_mutations.iter().map(|l| line_bytes(l)).sum());
        let fitting = self.count_fitting(&mut left, ToolEffect::is_mutation, |eff| {
            line_bytes(&render_bullet(eff))
        });
        self.render_lines(fitting, max_reads, max_execs)
    }

    /// Canonical markdown bullet rendering shared by post-compaction injection and eval checkpoints.
    pub fn render_lines(&self, max_mutations: usize, max_reads: usize, max_execs: usize) -> Vec<String> {
        let (bounded, omitted) = self.bounded(max_mutations, max_reads, max_execs);
        let mut lines = Vec::new();
        let mut emitted_mut_note = false;
        let mut emitted_read_note = false;

        for eff in &bounded.entries {
            if !eff.is_mutation() && !emitted_mut_note && omitted.mutations > 0 {
                lines.push(format!(
                    "- (+{} earlier edited/created files in archive)",
                    omitted.mutations
                ));
                emitted_mut_note = true;
            }
            if matches!(eff, ToolEffect::Exec { .. }) && !emitted_read_note && omitted.reads > 0 {
                lines.push(format!("- (+{} earlier read files in archive)", omitted.reads));
                emitted_read_note = true;
            }
            lines.push(render_bullet(eff));
        }
        if !emitted_mut_note && omitted.mutations > 0 {
            lines.push(format!(
                "- (+{} earlier edited/created files in archive)",
                omitted.mutations
            ));
        }
        if !emitted_read_note && omitted.reads > 0 {
            lines.push(format!("- (+{} earlier read files in archive)", omitted.reads));
        }
        if omitted.execs > 0 {
            lines.push(format!("- (+{} earlier exec commands in archive)", omitted.execs));
        }
        lines
    }
}

fn render_bullet(eff: &ToolEffect) -> String {
    format!("- {}", eff.render_line())
}

fn same_effect_target(a: &ToolEffect, b: &ToolEffect) -> bool {
    match (a, b) {
        (
            ToolEffect::Edit { path: p1, .. } | ToolEffect::Create { path: p1, .. },
            ToolEffect::Edit { path: p2, .. } | ToolEffect::Create { path: p2, .. },
        )
        | (ToolEffect::Read { path: p1, .. }, ToolEffect::Read { path: p2, .. }) => p1 == p2,
        (ToolEffect::Exec { summary: s1, .. }, ToolEffect::Exec { summary: s2, .. }) => s1 == s2,
        _ => false,
    }
}

fn effect_rank(eff: &ToolEffect) -> (bool, bool) {
    let (ToolEffect::Read { status, .. }
    | ToolEffect::Edit { status, .. }
    | ToolEffect::Create { status, .. }
    | ToolEffect::Exec { status, .. }) = eff;
    (
        *status == EffectStatus::Confirmed,
        matches!(eff, ToolEffect::Create { .. }),
    )
}

/// Timestamped git observation of a shared working tree (never attributed to a single session).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceSnapshot {
    Clean {
        branch: Option<String>,
        head: String,
    },
    Dirty {
        branch: Option<String>,
        head: String,
        changed_paths: Vec<String>,
    },
    Detached {
        head: String,
        dirty: bool,
    },
    OperationInProgress {
        operation: String,
    },
    NotARepo,
    Unavailable {
        reason: String,
    },
}

/// Temporal ceiling enforced on every archive query so Tier 1 replay cannot read past `t_cut`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadCutoff {
    Live,
    At(EventSeq),
}

/// Incremental transcript ingestion state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestState {
    Synced,
    PartialLine,
    RotatedOrTruncated,
    Forked,
}

/// Transcript-derived count of compaction boundaries observed in a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionGeneration(pub u32);

/// Centralized behavioral limits and budgets (single source of truth across crates).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLimits {
    pub retention_days: u32,
    pub default_inspect_limit: usize,
    pub default_search_limit: usize,
    pub literal_min_chars: usize,
    pub snippet_radius_chars: usize,
    pub default_read_max_chars: usize,
    pub checkpoint_max_chars: usize,
    pub post_compact_max_bytes: usize,
    pub post_compact_max_reads: usize,
    pub post_compact_max_execs: usize,
}

impl Default for PolicyLimits {
    fn default() -> Self {
        Self {
            retention_days: 14,
            default_inspect_limit: 15,
            default_search_limit: 10,
            literal_min_chars: 3,
            snippet_radius_chars: 200,
            default_read_max_chars: 4_000,
            // Kept below Claude Code's 50,000-character spill-to-file threshold.
            checkpoint_max_chars: 40_000,
            // Above 10,000 characters (Claude Code) or 2,500 tokens at 4 bytes each (Codex),
            // hook output goes to a file and the agent sees only a preview.
            post_compact_max_bytes: 9_500,
            post_compact_max_reads: 10,
            post_compact_max_execs: 5,
        }
    }
}

impl PolicyLimits {
    /// Most bytes of an MCP result that a harness puts in front of the agent. Claude Code and `agy` save
    /// a longer one to a file, and Codex truncates it.
    pub fn tool_result_max_bytes(harness: Harness) -> usize {
        match harness {
            // Counted in characters, which are never more than the bytes.
            Harness::Claude => 50_000,
            // 10,000 tokens at 4 bytes each.
            Harness::Codex => 40_000,
            Harness::Agy => 10_240,
        }
    }
}

/// Rough token estimate (~4 bytes per token) used only when provider usage is absent.
pub fn estimate_tokens(char_len: usize) -> u64 {
    (char_len as u64).div_ceil(4)
}

/// Injected clock trait so time-dependent rules (retention, elapsed meter, snapshots) stay deterministic in tests.
pub trait Clock: Send + Sync {
    fn now_unix_secs(&self) -> u64;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SessionBindingError {
    #[error("missing session binding metadata for harness {0:?}")]
    MissingMetadata(Harness),
    #[error("unregistered tool_use_id `{0}` in call binding registry")]
    UnregisteredToolCall(String),
    #[error("ambiguous session binding")]
    Ambiguous,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReadError {
    #[error("event {0:?} not found within active cutoff")]
    EventNotFound(EventSeq),
    #[error("invalid or stale read cursor")]
    InvalidCursor,
    #[error("underlying transcript file is unavailable")]
    SourceUnavailable,
    #[error("literal search query must be at least {0} characters")]
    LiteralQueryTooShort(usize),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CheckpointError {
    #[error("checkpoint size {projected_chars} chars exceeds hard limit {max_chars} chars")]
    BudgetExceeded { projected_chars: usize, max_chars: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_trail_fold_preserves_session_effects_only() {
        let trail = ArtifactTrail::fold([
            ToolEffect::Read {
                path: "src/lib.rs".into(),
                status: EffectStatus::Confirmed,
            },
            ToolEffect::Edit {
                path: "src/lib.rs".into(),
                status: EffectStatus::Attempted,
            },
        ]);
        assert_eq!(trail.entries.len(), 2);
    }

    #[test]
    fn a_full_trail_keeps_the_files_touched_last() {
        let edit = |path: &str, status| ToolEffect::Edit {
            path: path.into(),
            status,
        };
        let trail = ArtifactTrail::fold([
            edit("reworked.rs", EffectStatus::Confirmed),
            edit("old.rs", EffectStatus::Confirmed),
            edit("recent.rs", EffectStatus::Confirmed),
            edit("reworked.rs", EffectStatus::Attempted),
        ]);

        let (bounded, omitted) = trail.bounded(2, 0, 0);

        assert_eq!(
            bounded.entries,
            [
                edit("recent.rs", EffectStatus::Confirmed),
                edit("reworked.rs", EffectStatus::Confirmed),
            ]
        );
        assert_eq!(omitted.mutations, 1);
    }

    #[test]
    fn a_changed_file_has_one_entry_that_says_what_happened_to_it() {
        let create = |status| ToolEffect::Create {
            path: "a.rs".into(),
            status,
        };
        let edit = |status| ToolEffect::Edit {
            path: "a.rs".into(),
            status,
        };
        use EffectStatus::{Attempted, Confirmed};

        let cases = [
            ([create(Confirmed), edit(Confirmed)], create(Confirmed)),
            ([create(Attempted), edit(Confirmed)], edit(Confirmed)),
            ([edit(Confirmed), create(Attempted)], edit(Confirmed)),
        ];
        for (effects, entry) in cases {
            assert_eq!(ArtifactTrail::fold(effects).entries, [entry]);
        }
    }

    #[test]
    fn a_repeated_command_has_one_entry_where_it_ran_last() {
        let exec = |summary: &str| ToolEffect::Exec {
            summary: summary.into(),
            status: EffectStatus::Confirmed,
        };
        let trail = ArtifactTrail::fold([exec("cargo test"), exec("cargo fmt"), exec("cargo test")]);
        assert_eq!(trail.entries, [exec("cargo fmt"), exec("cargo test")]);
    }

    #[test]
    fn a_shortened_trail_accounts_for_every_entry_it_left_out() {
        let status = EffectStatus::Confirmed;
        let trail = ArtifactTrail::fold((0..3).flat_map(|i| {
            let path = format!("{i}.rs");
            [
                ToolEffect::Read {
                    path: path.clone(),
                    status,
                },
                ToolEffect::Edit { path, status },
                ToolEffect::Exec {
                    summary: format!("run {i}"),
                    status,
                },
            ]
        }));
        for (mutations, reads, execs) in [
            (3, 3, 3),
            (1, 1, 1),
            (0, 0, 0),
            (1, 3, 3),
            (3, 1, 3),
            (3, 3, 1),
            (1, 0, 0),
            (0, 1, 0),
            (0, 0, 1),
        ] {
            let (bounded, omitted) = trail.bounded(mutations, reads, execs);
            let left_out = trail.entries.len() - bounded.entries.len();
            assert_eq!(omitted.is_empty(), left_out == 0);

            let lines = trail.render_lines(mutations, reads, execs);
            let notes: Vec<usize> = lines
                .iter()
                .filter_map(|line| line.strip_prefix("- (+")?.split(' ').next()?.parse().ok())
                .collect();
            assert_eq!(lines.len() - notes.len(), bounded.entries.len());
            assert_eq!(notes.iter().sum::<usize>(), left_out, "{lines:#?}");
            assert!(!notes.contains(&0), "{lines:#?}");
        }
    }

    #[test]
    fn a_byte_budget_drops_the_earliest_changes_first() {
        let edit = |i: usize| ToolEffect::Edit {
            path: format!("src/a/much/longer/path/than/the/reads/é{i:03}.rs"),
            status: EffectStatus::Confirmed,
        };
        let read = |i: usize| ToolEffect::Read {
            path: format!("{i}.md"),
            status: EffectStatus::Confirmed,
        };
        let trail = ArtifactTrail::fold((0..100).map(edit).chain((0..10).map(read)));
        let all = trail.render_lines(usize::MAX, 10, 5);
        let bytes = |lines: &[String]| lines.iter().map(|l| l.len() + 1).sum::<usize>();

        assert_eq!(trail.render_within(bytes(&all) + 100, 10, 5), all);

        let budget = 1_000;
        let lines = trail.render_within(budget, 10, 5);
        assert!(bytes(&lines) <= budget);
        assert!(lines.contains(&render_bullet(&edit(99))));
        assert!(!lines.contains(&render_bullet(&edit(0))));
        assert!(lines.contains(&render_bullet(&read(0))));
        assert!(lines.iter().any(|l| l.contains("earlier edited/created files")));
    }

    #[test]
    fn provenance_reads_back_as_it_was_stored() {
        for provenance in [
            Provenance::Human,
            Provenance::Assistant,
            Provenance::ToolResult,
            Provenance::System,
            Provenance::Reminder,
            Provenance::HookInjected,
            Provenance::CompactSummary,
            Provenance::Checkpoint,
            Provenance::Peer,
            Provenance::Unattributed,
        ] {
            assert_eq!(Provenance::parse(provenance.as_str()), Some(provenance));
        }
    }

    #[test]
    fn default_checkpoint_cap_stays_below_claude_spill_threshold() {
        assert!(PolicyLimits::default().checkpoint_max_chars < 50_000);
    }
}
