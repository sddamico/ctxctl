//! Application use cases and port orchestration (`Ingest`, `Search`, `Read`, `Inspect`, `BindCall`).

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

pub mod config;
mod context_limits;
pub mod git;
mod session;

use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ctxctl_domain::{
    ArtifactTrail, Clock, EventSeq, InspectDetail, InspectReport, MeterSnapshot, ModelCatalog, PostCompactContext,
    Provenance, ReadPage, SearchHit, SearchMode, SearchQuery, SessionBindingError, WorkspaceSnapshot,
};
use ctxctl_store::{ArchiveStore, IngestOutcome, SessionRecord, StoreError};
use thiserror::Error;

pub use config::AppConfig;
pub use context_limits::{CodexConfig, CompactAt, ConfigFile, ContextLimits};
pub use session::{BoundSession, CallIdentity, HookIdentity, PinnedSession};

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
    #[expect(clippy::disallowed_methods, reason = "this is the system's `Clock`")]
    fn now_unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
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

    pub fn ingest(&self, session: &BoundSession) -> Result<IngestOutcome, AppError> {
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

    pub fn capture_workspace_snapshot(
        &self,
        session: &BoundSession,
        cwd: &Path,
    ) -> Result<WorkspaceSnapshot, AppError> {
        let snap = git::observe_workspace(cwd);
        self.store
            .record_workspace_snapshot(session.key(), &snap, self.clock.as_ref())?;
        Ok(snap)
    }

    /// The session's meter, at most once per turn: two hooks can fire for the same one.
    pub fn meter_for_new_turn(&self, session: &BoundSession) -> Result<Option<MeterSnapshot>, AppError> {
        // A harness can run a session's first hooks before it writes the transcript.
        if !session.transcript_path().exists() {
            return Ok(None);
        }
        self.ingest(session)?;
        let key = session.key();
        let Some(inputs) = self.store.load_meter_inputs(key)? else {
            return Ok(None);
        };
        let Some(last) = inputs.usage.last() else {
            return Ok(None);
        };
        if !self.store.claim_meter_turn(key, inputs.usage.turns)? {
            return Ok(None);
        }
        let spec = inputs.model.as_deref().and_then(|m| self.catalog.lookup(m));
        let known = inputs.context_window.or_else(|| spec.map(|s| s.context_window));
        let limits = &self.config.context_limits;
        let context_window = limits.window(key.harness(), known);
        let compaction_limit = limits.compaction(key.harness(), inputs.model.as_deref(), context_window);
        let estimated_cost_usd = spec.map(|s| s.estimate_cost_usd(inputs.usage.cumulative));
        let elapsed_secs = self.clock.now_unix_secs().saturating_sub(inputs.started_at);
        Ok(Some(MeterSnapshot {
            turn: inputs.usage.turns,
            context_tokens: last.context_tokens,
            context_window,
            compaction_limit,
            cumulative: inputs.usage.cumulative,
            estimated_cost_usd,
            elapsed_secs,
        }))
    }

    /// What the session did, and the state of the checkout it worked in.
    pub fn post_compact_context(
        &self,
        session: &BoundSession,
        cwd: Option<&Path>,
    ) -> Result<PostCompactContext, AppError> {
        if session.transcript_path().exists() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "what the archive already holds is still worth handing back"
            )]
            let _ = self.ingest(session);
        }
        let trail = self.artifact_trail(session)?;
        let workspace = match cwd {
            Some(dir) => Some(self.capture_workspace_snapshot(session, dir)?),
            None => self.store.latest_workspace_snapshot(session.key())?,
        };
        Ok(PostCompactContext { trail, workspace })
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

    pub fn artifact_trail(&self, session: &BoundSession) -> Result<ArtifactTrail, AppError> {
        Ok(self.store.artifact_trail(session.key(), session.cutoff())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::{EffectStatus, PolicyLimits, ToolEffect};
    use serde_json::json;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            self.0
        }
    }

    pub(crate) fn make_app(tmp: &TempDir, now: u64) -> CtxApp {
        let cfg = AppConfig {
            state_dir: tmp.path().join("state"),
            claude_config_dir: tmp.path().join("claude"),
            codex_home: tmp.path().join("codex"),
            agy_data_dir: tmp.path().join("agy"),
            context_limits: ContextLimits {
                claude_unknown_model_window: Some(262_144),
                ..Default::default()
            },
            limits: PolicyLimits::default(),
        };
        CtxApp::open(cfg, Arc::new(FixedClock(now))).unwrap()
    }

    fn claude_session(session_id: &str, transcript: &Path) -> BoundSession {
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
            let meter = app.meter_for_new_turn(&session).unwrap().unwrap();
            let summary = InspectRequest {
                detail: InspectDetail::Summary,
                limit: None,
            };
            let report = app.inspect(&session, summary).unwrap();
            assert_eq!(report.context_window, Some(window));
            assert_eq!(meter.context_window, Some(window));
        }
    }

    #[test]
    fn shared_git_checkout_keeps_session_artifact_trails_disjoint() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["init", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
        fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();

        let app = make_app(&tmp, 1_700_000_000);
        let t1 = tmp.path().join("s1.jsonl");
        let t2 = tmp.path().join("s2.jsonl");
        fs::write(
            &t1,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"Edit\",\"input\":{\"file_path\":\"a.rs\"}}]}}\n",
        )
        .unwrap();
        fs::write(
            &t2,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"c2\",\"name\":\"Edit\",\"input\":{\"file_path\":\"b.rs\"}}]}}\n",
        )
        .unwrap();

        let [s1, s2] = [("s1", &t1), ("s2", &t2)].map(|(id, transcript)| claude_session(id, transcript));
        app.ingest(&s1).unwrap();
        app.ingest(&s2).unwrap();
        let snap = app.capture_workspace_snapshot(&s1, &repo).unwrap();
        assert!(matches!(snap, WorkspaceSnapshot::Dirty { .. }));

        let trail1 = app.artifact_trail(&s1).unwrap();
        let trail2 = app.artifact_trail(&s2).unwrap();
        assert_eq!(
            trail1.entries,
            vec![ToolEffect::Edit {
                path: "a.rs".into(),
                status: EffectStatus::Attempted
            }]
        );
        assert_eq!(
            trail2.entries,
            vec![ToolEffect::Edit {
                path: "b.rs".into(),
                status: EffectStatus::Attempted
            }]
        );
    }

    #[test]
    fn meter_emits_at_most_once_per_turn() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_120);
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(&transcript, include_str!("../../../tests/fixtures/claude_sample.jsonl")).unwrap();
        let session = claude_session("s-meter", &transcript);

        let first = app.meter_for_new_turn(&session).unwrap();
        assert_eq!(first.map(|meter| meter.turn), Some(1));

        // Second call on the same turn (e.g. concurrent hook) is suppressed.
        let second = app.meter_for_new_turn(&session).unwrap();
        assert!(second.is_none());
    }
}
