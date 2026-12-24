//! Application use cases and port orchestration (`Ingest`, `Search`, `Read`, `Inspect`, `BindCall`).

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

pub mod config;
mod context_limits;
mod diagnose;
mod git;
mod lifecycle;
mod session;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ctxctl_domain::{
    Clock, EventSeq, InspectDetail, InspectReport, ModelCatalog, Provenance, ReadPage, SearchHit, SearchMode,
    SearchQuery, SessionBindingError,
};
use ctxctl_store::{ArchiveStore, IngestOutcome, SessionRecord, StoreError};
use thiserror::Error;

pub use config::AppConfig;
pub use context_limits::{CodexConfig, CompactAt, ConfigFile, ContextLimits};
pub use diagnose::{Finding, SetIn, Severity, diagnose};
pub use lifecycle::{SessionStarted, StepError};
pub use session::{BoundSession, CallIdentity, HookIdentity, LocalTranscript, PinnedSession, local_transcripts};

#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Binding(#[from] SessionBindingError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("transcript file not found for session `{0}`")]
    TranscriptNotFound(String),
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> u64 {
        #[expect(clippy::disallowed_methods, reason = "this is the system's `Clock`")]
        let now = SystemTime::now();
        now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

/// What `context_inspect` was asked for. The backend fills in what the caller leaves out.
#[derive(Clone, Copy, Debug)]
pub struct InspectRequest {
    pub detail: InspectDetail,
    pub limit: Option<usize>,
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

pub struct CtxApp {
    config: AppConfig,
    store: ArchiveStore,
    catalog: ModelCatalog,
    clock: Arc<dyn Clock>,
}

impl CtxApp {
    pub fn open(config: AppConfig, clock: Arc<dyn Clock>) -> Result<Self, AppError> {
        let store = ArchiveStore::open(&config.state_dir)?;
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

    pub fn inspect(&self, session: &BoundSession, request: InspectRequest) -> Result<InspectReport, AppError> {
        self.ingest(session)?;
        let key = session.key();
        let lim = request.limit.unwrap_or(self.config.limits.default_inspect_limit);
        let mut report = self
            .store
            .inspect(key, request.detail, lim, session.cutoff(), &self.catalog)?;
        let limits = &self.config.context_limits;
        report.context_window = limits.window(key.harness(), report.context_window);
        report.compaction_limit = limits.compaction(key.harness(), report.model.as_deref(), report.context_window);
        Ok(report)
    }

    pub fn search(&self, session: &BoundSession, request: SearchRequest) -> Result<Vec<SearchHit>, AppError> {
        self.ingest(session)?;
        let limits = self.config.limits;
        let query = SearchQuery {
            query: request.query,
            mode: request.mode,
            provenance: request.provenance,
            limit: request.limit.unwrap_or(limits.default_search_limit),
            cutoff: session.cutoff(),
        };
        Ok(self.store.search(session.key(), &query, limits)?)
    }

    pub fn read(&self, session: &BoundSession, request: &ReadRequest) -> Result<ReadPage, AppError> {
        self.ingest(session)?;
        let max_chars = request.max_chars.unwrap_or(self.config.limits.default_read_max_chars);
        Ok(self.store.read_event(
            session.key(),
            request.event_seq,
            request.cursor.as_deref(),
            max_chars,
            session.cutoff(),
        )?)
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, AppError> {
        Ok(self.store.list_sessions()?)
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
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            self.0
        }
    }

    pub(crate) fn make_app(tmp: &TempDir, now: u64) -> CtxApp {
        let config = AppConfig {
            context_limits: ContextLimits {
                claude_unknown_model_window: Some(262_144),
                ..Default::default()
            },
            ..AppConfig::rooted_at(tmp.path())
        };
        CtxApp::open(config, Arc::new(FixedClock(now))).unwrap()
    }

    pub(crate) fn claude_session(session_id: &str, transcript: &Path) -> BoundSession {
        let identity = HookIdentity::Claude {
            session_id: session_id.into(),
            agent_id: None,
            main_transcript: transcript.into(),
        };
        identity.bind().unwrap()
    }

    #[test]
    fn only_models_that_claude_code_does_not_recognize_take_its_declared_window() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        for (model, window) in [("local", 262_144), ("claude-opus-5-6", 1_000_000)] {
            let path = tmp.path().join(format!("{model}.jsonl"));
            let turn = json!({
                "type": "assistant",
                "message": {
                    "id": "msg_01",
                    "role": "assistant",
                    "model": model,
                    "content": [{"type": "text", "text": "done"}],
                    "usage": {"input_tokens": 26_214, "output_tokens": 5}
                }
            });
            fs::write(&path, format!("{turn}\n")).unwrap();
            let session = claude_session(model, &path);
            let meter = app.turn_started(&session).unwrap().unwrap();
            let summary = InspectRequest {
                detail: InspectDetail::Summary,
                limit: None,
            };
            let report = app.inspect(&session, summary).unwrap();
            assert_eq!(report.context_window, Some(window));
            assert_eq!(meter.context_window, Some(window));
        }
    }
}
