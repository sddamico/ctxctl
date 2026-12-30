//! Application use cases and port orchestration (`Ingest`, `Search`, `Read`, `Inspect`, `BindCall`).

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]
#![cfg_attr(
    test,
    expect(clippy::disallowed_macros, reason = "the tests write transcripts and settings")
)]

pub mod config;
mod context_limits;
mod diagnose;
mod git;
mod history;
mod inspect;
mod lifecycle;
mod plugin_fingerprint;
mod session;
mod versions;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ctxctl_domain::{
    Clock, EventSeq, Harness, ModelCatalog, Provenance, ReadCutoff, ReadError, ReadPage, SearchError, SearchMode,
    SearchQuery, SearchResults, SessionBindingError, SkippedRows,
};
use ctxctl_store::{ArchiveStore, IngestOutcome, SessionArchive, SessionRecord, StoreError};
use thiserror::Error;

pub use config::AppConfig;
pub use context_limits::{CodexConfig, CompactAt, ConfigFile, ContextLimits};
pub use diagnose::{Finding, SetIn, Severity, diagnose};
pub use history::SessionHistory;
pub use inspect::{ContextUsage, InspectRequest, InspectResult, InspectedDetail};
pub use lifecycle::{SessionStarted, StepError};
pub use session::{BoundSession, CallIdentity, HookIdentity, LocalTranscript, PinnedSession, local_transcripts};
pub use versions::ArchiveVersions;

/// The text of an `Archive` or `OpenArchive` leaves the cause to `source`, which can quote SQLite and
/// name files. That is for stderr, not for the agent.
#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Binding(#[from] SessionBindingError),
    #[error("transcript file not found for session `{0}`")]
    TranscriptNotFound(String),
    #[error(transparent)]
    Read(ReadError),
    #[error(transparent)]
    Search(SearchError),
    #[error("another ctxctl process is writing to the archive; try again in a few seconds")]
    ArchiveBusy,
    #[error("could not open the archive")]
    OpenArchive(#[source] ArchiveFailure),
    #[error("could not use the archive")]
    Archive(#[source] ArchiveFailure),
}

/// What went wrong in the archive, to print and not to match on.
#[derive(Debug, Error)]
#[error(transparent)]
pub struct ArchiveFailure(StoreError);

impl From<StoreError> for AppError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::Read(err) => Self::Read(err),
            StoreError::Search(err) => Self::Search(err),
            StoreError::Busy => Self::ArchiveBusy,
            StoreError::TranscriptNotFound(canonical_id) => Self::TranscriptNotFound(canonical_id),
            StoreError::Sqlite(_) | StoreError::Io(_) | StoreError::Json(_) => Self::Archive(ArchiveFailure(err)),
        }
    }
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> u64 {
        #[expect(clippy::disallowed_methods, reason = "this is the system's `Clock`")]
        let now = SystemTime::now();
        now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

#[derive(Clone, Debug)]
pub struct SearchRequest {
    pub query: String,
    pub mode: SearchMode,
    pub provenance: Option<Vec<Provenance>>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct ReadRequest {
    pub event_seq: EventSeq,
    pub cursor: Option<String>,
    pub max_chars: Option<usize>,
}

/// What the registry knows about an indexed session, and what its archive left out.
#[derive(Debug)]
pub struct SessionSummary {
    pub canonical_id: String,
    pub harness: Harness,
    pub transcript_path: PathBuf,
    pub started_at: u64,
    pub last_seen_at: u64,
    pub last_meter_turn: u32,
    /// `None` until this version of ctxctl indexes the session. One archive that can't be read doesn't
    /// stop the others from being listed.
    pub skipped: Result<Option<SkippedRows>, AppError>,
}

pub struct CtxApp {
    config: AppConfig,
    store: ArchiveStore,
    catalog: ModelCatalog,
    clock: Arc<dyn Clock>,
}

impl CtxApp {
    pub fn open(config: AppConfig, clock: Arc<dyn Clock>) -> Result<Self, AppError> {
        let store = ArchiveStore::open(&config.state_dir).map_err(|err| AppError::OpenArchive(ArchiveFailure(err)))?;
        Ok(Self {
            config,
            store,
            catalog: ModelCatalog,
            clock,
        })
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    fn ingest(&self, session: &BoundSession) -> Result<IngestOutcome, AppError> {
        Ok(self
            .store
            .ingest_session(session.key(), session.transcript_path(), self.clock.as_ref())?)
    }

    /// Indexes the session's new rows and opens its archive.
    fn up_to_date_archive(&self, session: &BoundSession) -> Result<SessionArchive, AppError> {
        self.ingest(session)?;
        let archive = self.store.archive_at(session.key(), session.cutoff())?;
        // Only another process that purged it just now leaves none.
        archive.ok_or(AppError::ArchiveBusy)
    }

    pub fn search(&self, session: BoundSession, request: SearchRequest) -> Result<SearchResults, AppError> {
        let archive = self.up_to_date_archive(&session)?;
        let limits = self.config.limits;
        let query = SearchQuery {
            query: request.query,
            mode: request.mode,
            provenance: request.provenance,
            limit: request.limit.unwrap_or(limits.default_search_limit),
        };
        Ok(archive.search(&query, limits)?)
    }

    pub fn read(&self, session: BoundSession, request: &ReadRequest) -> Result<ReadPage, AppError> {
        let archive = self.up_to_date_archive(&session)?;
        let max_chars = request.max_chars.unwrap_or(self.config.limits.default_read_max_chars);
        Ok(archive.read_event(request.event_seq, request.cursor.as_deref(), max_chars)?)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, AppError> {
        let sessions = self.store.list_sessions()?;
        let summaries = sessions.into_iter().map(|record| SessionSummary {
            skipped: self.skipped_rows(&record),
            canonical_id: record.canonical_id,
            harness: record.harness,
            transcript_path: record.transcript_path,
            started_at: record.started_at,
            last_seen_at: record.last_seen_at,
            last_meter_turn: record.last_meter_turn,
        });
        Ok(summaries.collect())
    }

    fn skipped_rows(&self, session: &SessionRecord) -> Result<Option<SkippedRows>, AppError> {
        let archive = self.store.archive_at(&session.session_key, ReadCutoff::Live)?;
        Ok(archive.map(|archive| archive.skipped_rows()).transpose()?)
    }

    pub fn purge_session(&self, canonical_id: &str) -> Result<bool, AppError> {
        Ok(self.store.purge_session(canonical_id)?)
    }

    pub fn purge_older_than(&self, days: u32) -> Result<usize, AppError> {
        Ok(self.store.purge_older_than(days, self.clock.as_ref())?)
    }

    pub fn purge_all(&self) -> Result<usize, AppError> {
        Ok(self.store.purge_all()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    pub(crate) struct FixedClock(pub(crate) u64);
    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            self.0
        }
    }

    pub(crate) fn make_app(tmp: &TempDir, now: u64) -> CtxApp {
        CtxApp::open(AppConfig::rooted_at(tmp.path()), Arc::new(FixedClock(now))).unwrap()
    }

    pub(crate) fn claude_session(session_id: &str, transcript: &Path) -> BoundSession {
        let identity = HookIdentity::Claude {
            session_id: session_id.into(),
            agent_id: None,
            main_transcript: transcript.into(),
            window: None,
        };
        identity.bind().unwrap()
    }
}
