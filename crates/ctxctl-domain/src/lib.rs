#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

pub mod archive;
pub mod redaction;
pub mod usage;

use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use archive::{
    ArchivedEvent, EventPreview, EventSummary, HumanQuote, InspectDetail, ReadCursor, ReadPage, ReadPayload, SearchHit,
    SearchMode, SearchQuery, SearchResults, SkippedRows, UnrecognizedRows,
};
pub use redaction::{REDACTED_MARKER, REDACTOR_VERSION, RedactedName, RedactedText, Redactor};
pub use usage::{
    CompactionLimit, METER_PREFIX, MeterSnapshot, ModelCatalog, ModelSpec, ModelUsage, ReplyUsage, ReportedWindow,
    SessionUsage, Turn, UsageSnapshot,
};

/// Harness that owns a session transcript and lifecycle hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Agy,
}

impl Harness {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Agy];

    pub fn as_str(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Agy => "agy",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("unknown harness `{0}`")]
pub struct UnknownHarness(String);

impl FromStr for Harness {
    type Err = UnknownHarness;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let mut all = Self::ALL.into_iter();
        all.find(|harness| harness.as_str() == name)
            .ok_or_else(|| UnknownHarness(name.into()))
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

    /// Stable canonical string key used in `registry.db` and for deriving the names of the session's archives.
    pub fn canonical_id(&self) -> String {
        let harness = self.harness().as_str();
        match self {
            SessionKey::Claude {
                session_id,
                agent_id: Some(agent),
            } => format!("{harness}:{session_id}:{agent}"),
            SessionKey::Claude {
                session_id: id,
                agent_id: None,
            }
            | SessionKey::Codex { thread_id: id }
            | SessionKey::Agy { conversation_id: id } => format!("{harness}:{id}"),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid canonical session key `{0}`")]
pub struct InvalidSessionKey(String);

/// Reads a `canonical_id` back.
impl FromStr for SessionKey {
    type Err = InvalidSessionKey;

    fn from_str(canonical_id: &str) -> Result<Self, Self::Err> {
        let mut parts = canonical_id.splitn(3, ':');
        let harness = parts.next().and_then(|name| name.parse().ok());
        match (harness, parts.next(), parts.next()) {
            (Some(Harness::Claude), Some(session_id), agent_id) => Ok(Self::Claude {
                session_id: session_id.into(),
                agent_id: agent_id.filter(|id| !id.is_empty()).map(str::to_string),
            }),
            (Some(Harness::Codex), Some(thread_id), None) => Ok(Self::Codex {
                thread_id: thread_id.into(),
            }),
            (Some(Harness::Agy), Some(conversation_id), None) => Ok(Self::Agy {
                conversation_id: conversation_id.into(),
            }),
            _ => Err(InvalidSessionKey(canonical_id.into())),
        }
    }
}

/// Monotonic 1-based sequence number for an event inside one session archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EventSeq(pub u64);

/// Where an event came from.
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
    Peer,
    Unattributed,
}

impl Provenance {
    pub const ALL: [Self; 9] = [
        Self::Human,
        Self::Assistant,
        Self::ToolResult,
        Self::System,
        Self::Reminder,
        Self::HookInjected,
        Self::CompactSummary,
        Self::Peer,
        Self::Unattributed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Provenance::Human => "human",
            Provenance::Assistant => "assistant",
            Provenance::ToolResult => "tool_result",
            Provenance::System => "system",
            Provenance::Reminder => "reminder",
            Provenance::HookInjected => "hook_injected",
            Provenance::CompactSummary => "compact_summary",
            Provenance::Peer => "peer",
            Provenance::Unattributed => "unattributed",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("unknown provenance `{0}`")]
pub struct UnknownProvenance(String);

impl FromStr for Provenance {
    type Err = UnknownProvenance;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let mut all = Self::ALL.into_iter();
        all.find(|provenance| provenance.as_str() == name)
            .ok_or_else(|| UnknownProvenance(name.into()))
    }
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

    #[must_use]
    pub fn confirmed(mut self) -> Self {
        let (Self::Read { status, .. }
        | Self::Edit { status, .. }
        | Self::Create { status, .. }
        | Self::Exec { status, .. }) = &mut self;
        *status = EffectStatus::Confirmed;
        self
    }

    pub fn is_mutation(&self) -> bool {
        matches!(self, Self::Create { .. } | Self::Edit { .. })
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

    #[must_use]
    pub fn plus(self, other: Self) -> Self {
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
    /// so neither eval checkpoints nor `context_inspect(detail="trail")` blow up tool-output limits.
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
    pub fn count_fitting(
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
        /// The first of them. `changed_count` says how many there are.
        changed_paths: Vec<String>,
        /// Missing from the snapshots that 0.1.14 and earlier stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changed_count: Option<usize>,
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

/// Why a harness started a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionSource {
    Startup,
    Resume,
    Clear,
    Compact,
    /// One that a newer harness added.
    #[serde(other)]
    Other,
}

impl SessionSource {
    /// Whether the model has just lost what the session did.
    pub fn drops_context(self, harness: Harness) -> bool {
        match harness {
            Harness::Claude => matches!(self, Self::Clear | Self::Compact),
            Harness::Codex | Harness::Agy => self == Self::Compact,
        }
    }
}

/// What a session gets back after its harness compacts or clears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostCompactContext {
    pub trail: ArtifactTrail,
    pub workspace: Option<WorkspaceSnapshot>,
}

/// How far into a session an archive may be read, so a replay can't read its own future. What the rows
/// between two events say, such as their usage, belongs to the first of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadCutoff {
    Live,
    At(EventSeq),
}

/// The text of a compaction whose summary the harness left out or encrypted.
pub const NO_READABLE_SUMMARY: &str = "Conversation compacted";

/// Transcript-derived count of compaction boundaries observed in a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionGeneration(pub u32);

/// Centralized behavioral limits and budgets (single source of truth across crates).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLimits {
    pub default_inspect_limit: usize,
    pub max_inspect_limit: usize,
    pub event_preview_chars: usize,
    /// Most entries of each kind in the trail that `context_inspect` lists. A larger limit in the
    /// request lists more file changes, and a smaller one fewer reads and execs.
    pub inspect_trail_mutations: usize,
    pub inspect_trail_max_reads: usize,
    pub inspect_trail_max_execs: usize,
    pub default_search_limit: usize,
    /// Models ask for 50 or 100 hits when they want all of them.
    pub max_search_limit: usize,
    pub literal_min_chars: usize,
    pub snippet_radius_chars: usize,
    pub default_read_max_chars: usize,
    pub min_read_chars: usize,
    pub max_read_chars: usize,
    pub post_compact_max_bytes: usize,
    pub post_compact_max_reads: usize,
    pub post_compact_max_execs: usize,
}

impl Default for PolicyLimits {
    fn default() -> Self {
        Self {
            default_inspect_limit: 15,
            max_inspect_limit: 200,
            event_preview_chars: 120,
            inspect_trail_mutations: 200,
            inspect_trail_max_reads: 30,
            inspect_trail_max_execs: 15,
            default_search_limit: 10,
            max_search_limit: 100,
            literal_min_chars: 3,
            snippet_radius_chars: 200,
            default_read_max_chars: 4_000,
            min_read_chars: 100,
            max_read_chars: 20_000,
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

/// Injected clock trait so time-dependent rules (purge by age, elapsed meter, snapshots) stay deterministic in tests.
pub trait Clock: Send + Sync {
    fn now_unix_secs(&self) -> u64;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SessionBindingError {
    #[error("missing session binding metadata")]
    MissingMetadata,
    #[error("unregistered tool_use_id `{0}` in call binding registry")]
    UnregisteredToolCall(String),
    #[error("no thread ID in the rollout's name `{}`", .0.display())]
    UnnamedRollout(PathBuf),
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum ReadError {
    #[error("this session has no event {}", .0.0)]
    EventNotFound(EventSeq),
    #[error("this is not a cursor for this event; leave it out to read from the start")]
    InvalidCursor,
    #[error("ctxctl's redaction changed after it gave this cursor; leave it out to read from the start")]
    StaleCursor,
    #[error("event {} can't be read back: {cause}", .seq.0)]
    Unreadable { seq: EventSeq, cause: UnreadableCause },
}

/// Why a transcript no longer gives an event that was indexed from it.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum UnreadableCause {
    #[error("the transcript can't be opened")]
    TranscriptUnavailable,
    #[error("the transcript changed after it was indexed")]
    TranscriptChanged,
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SearchError {
    #[error("a literal query needs at least {min_chars} characters; `fts` finds shorter words")]
    LiteralQueryTooShort { min_chars: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_canonical_id_names_the_session_it_came_from() {
        let claude = |agent_id: Option<&str>| SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: agent_id.map(str::to_string),
        };
        for key in [
            claude(None),
            claude(Some("agent-2")),
            SessionKey::Codex { thread_id: "t1".into() },
            SessionKey::Agy {
                conversation_id: "c1".into(),
            },
        ] {
            assert_eq!(key.canonical_id().parse(), Ok(key));
        }
    }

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
            assert_eq!(omitted.mutations + omitted.reads + omitted.execs, left_out);
        }
    }

    /// serde refuses an unknown name with a message that quotes every name it knows.
    fn names_in_json<T: serde::de::DeserializeOwned>() -> Vec<String> {
        let refusal = serde_json::from_str::<T>("\"\"").err().unwrap().to_string();
        let quoted = refusal.split('`').skip(1).step_by(2).skip(1);
        quoted.map(str::to_string).collect()
    }

    /// The names that MCP and the command line offer and the archive stores are the ones that JSON reads,
    /// with none left out.
    #[test]
    fn every_name_is_listed_as_it_is_written() {
        assert_eq!(names_in_json::<Harness>(), Harness::ALL.map(Harness::as_str));
        assert_eq!(names_in_json::<Provenance>(), Provenance::ALL.map(Provenance::as_str));
        assert_eq!(names_in_json::<SearchMode>(), SearchMode::ALL.map(SearchMode::as_str));
        assert_eq!(
            names_in_json::<InspectDetail>(),
            InspectDetail::ALL.map(InspectDetail::as_str)
        );
        for harness in Harness::ALL {
            assert_eq!(harness.as_str().parse(), Ok(harness));
        }
        for provenance in Provenance::ALL {
            assert_eq!(provenance.as_str().parse(), Ok(provenance));
        }
    }
}
