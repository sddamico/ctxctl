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
pub use redaction::{REDACTOR_VERSION, RedactedText, Redactor};
pub use usage::{MeterSnapshot, ModelCatalog, ModelSpec, UsageSnapshot};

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

/// Operating mode of ctxctl. "Tier" is reserved exclusively for evaluations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    ProxyFree,
    ResetProxy,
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
}

/// Pure session-scoped fold of `ToolEffect`s up to a `ReadCutoff`.
/// Never merged with shared-checkout `WorkspaceSnapshot` state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactTrail {
    pub entries: Vec<ToolEffect>,
}

impl ArtifactTrail {
    /// Pure session-scoped fold deduplicating repeated touches of the same path/command
    /// and upgrading `Attempted` -> `Confirmed` when any confirmation succeeded.
    pub fn fold(effects: impl IntoIterator<Item = ToolEffect>) -> Self {
        let mut entries: Vec<ToolEffect> = Vec::new();
        for eff in effects {
            if let Some(existing) = entries.iter_mut().find(|e| same_effect_target(e, &eff)) {
                if effect_status(&eff) == EffectStatus::Confirmed {
                    set_effect_status(existing, EffectStatus::Confirmed);
                }
            } else {
                entries.push(eff);
            }
        }
        Self { entries }
    }

    /// Return a mutation-prioritized bounded trail (Create/Edit first, then recent Reads and Execs)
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

        let mut kept = Vec::new();
        // Keep earliest+latest mutations up to cap? Keep chronological slice up to `max_mutations`.
        kept.extend(mutations.into_iter().take(max_mutations));
        let read_skip = reads.len().saturating_sub(max_reads);
        kept.extend(reads.into_iter().skip(read_skip));
        let exec_skip = execs.len().saturating_sub(max_execs);
        kept.extend(execs.into_iter().skip(exec_skip));

        (Self { entries: kept }, omitted)
    }

    /// Canonical markdown bullet rendering shared by Stage 1 post-compaction injection,
    /// Stage 2 checkpoints, and `ctxctl-eval`.
    pub fn render_lines(&self, max_mutations: usize, max_reads: usize, max_execs: usize) -> Vec<String> {
        let (bounded, omitted) = self.bounded(max_mutations, max_reads, max_execs);
        let mut lines = Vec::new();
        let mut emitted_mut_note = false;
        let mut emitted_read_note = false;

        for eff in &bounded.entries {
            if !eff.is_mutation() && !emitted_mut_note && omitted.mutations > 0 {
                lines.push(format!(
                    "- (+{} more edited/created files in archive)",
                    omitted.mutations
                ));
                emitted_mut_note = true;
            }
            if matches!(eff, ToolEffect::Exec { .. }) && !emitted_read_note && omitted.reads > 0 {
                lines.push(format!("- (+{} more read files in archive)", omitted.reads));
                emitted_read_note = true;
            }
            lines.push(format!("- {}", eff.render_line()));
        }
        if !emitted_mut_note && omitted.mutations > 0 {
            lines.push(format!(
                "- (+{} more edited/created files in archive)",
                omitted.mutations
            ));
        }
        if !emitted_read_note && omitted.reads > 0 {
            lines.push(format!("- (+{} more read files in archive)", omitted.reads));
        }
        if omitted.execs > 0 {
            lines.push(format!("- (+{} earlier exec commands in archive)", omitted.execs));
        }
        lines
    }
}

fn same_effect_target(a: &ToolEffect, b: &ToolEffect) -> bool {
    match (a, b) {
        (ToolEffect::Read { path: p1, .. }, ToolEffect::Read { path: p2, .. }) => p1 == p2,
        (ToolEffect::Edit { path: p1, .. }, ToolEffect::Edit { path: p2, .. }) => p1 == p2,
        (ToolEffect::Create { path: p1, .. }, ToolEffect::Create { path: p2, .. }) => p1 == p2,
        (ToolEffect::Exec { summary: s1, .. }, ToolEffect::Exec { summary: s2, .. }) => s1 == s2,
        _ => false,
    }
}

fn effect_status(eff: &ToolEffect) -> EffectStatus {
    match eff {
        ToolEffect::Read { status, .. }
        | ToolEffect::Edit { status, .. }
        | ToolEffect::Create { status, .. }
        | ToolEffect::Exec { status, .. } => *status,
    }
}

fn set_effect_status(eff: &mut ToolEffect, new_status: EffectStatus) {
    match eff {
        ToolEffect::Read { status, .. }
        | ToolEffect::Edit { status, .. }
        | ToolEffect::Create { status, .. }
        | ToolEffect::Exec { status, .. } => *status = new_status,
    }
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
    #[error("transcript archive is lagging behind the current tool call")]
    ArchiveLagging,
    #[error("clear_context must be the sole tool call in its turn")]
    ParallelSiblingsNotAllowed,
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
    fn default_checkpoint_cap_stays_below_claude_spill_threshold() {
        assert!(PolicyLimits::default().checkpoint_max_chars < 50_000);
    }
}
