//! What happens at each point of a session that a harness has a hook for.

use std::path::Path;

use ctxctl_domain::{Harness, MeterSnapshot, PostCompactContext, SessionSource, WorkspaceSnapshot};
use thiserror::Error;

use crate::{AppError, BoundSession, CtxApp, git};

/// A step that failed. The steps after it still ran, because each is worth having without the others.
#[derive(Debug, Error)]
pub enum StepError {
    #[error("could not index the session")]
    Index(#[source] AppError),
    #[error("could not capture the workspace")]
    CaptureWorkspace(#[source] AppError),
    #[error("could not list the session's files")]
    ListFiles(#[source] AppError),
}

#[derive(Debug, Default)]
pub struct SessionStarted {
    /// What the session did, if its harness has just dropped that from the model's context.
    pub lost_context: Option<PostCompactContext>,
    pub failures: Vec<StepError>,
}

impl CtxApp {
    /// The session's meter, at most once per turn: two hooks can fire for the same one.
    pub fn turn_started(&self, session: BoundSession) -> Result<Option<MeterSnapshot>, AppError> {
        let key = session.key();
        if key.harness() == Harness::Agy && !self.config.agy_meter {
            return Ok(None);
        }
        if !session.transcript_path().exists() {
            return Ok(None);
        }
        let recorded = self.up_to_date_archive(&session)?.recorded_usage()?;
        if let Some(window) = session.reported_window() {
            self.store.record_reported_window(key, window)?;
        }
        let Some(last) = recorded.usage.last() else {
            return Ok(None);
        };
        if !self.store.claim_meter_turn(key, recorded.usage.turns)? {
            return Ok(None);
        }
        let usage = self.context_usage(&session, &recorded)?;
        let elapsed_secs = self.clock.now_unix_secs().saturating_sub(recorded.started_at);
        Ok(Some(MeterSnapshot {
            turn: recorded.usage.turns,
            context_tokens: last.context_tokens,
            context_window: usage.context_window,
            compaction_limit: usage.compaction_limit,
            cumulative: recorded.usage.cumulative(),
            estimated_cost_usd: usage.estimated_cost_usd,
            elapsed_secs,
        }))
    }

    /// Indexes what is about to leave the model's context, and returns what failed.
    pub fn before_compaction(&self, session: BoundSession, cwd: Option<&Path>) -> Vec<StepError> {
        let mut failures = Vec::new();
        failures.extend(self.ingest_if_written(&session).map_err(StepError::Index).err());
        if let Some(cwd) = cwd {
            failures.extend(self.capture_workspace(&session, cwd).1);
        }
        failures
    }

    pub fn session_started(&self, session: BoundSession, source: SessionSource, cwd: Option<&Path>) -> SessionStarted {
        let mut failures = Vec::new();
        let mut workspace = None;
        if let Some(cwd) = cwd {
            let (snapshot, failure) = self.capture_workspace(&session, cwd);
            workspace = Some(snapshot);
            failures.extend(failure);
        }
        if !source.drops_context(session.key().harness()) {
            return SessionStarted {
                lost_context: None,
                failures,
            };
        }

        // What the archive already holds is worth handing back even if the rest can't be indexed.
        failures.extend(self.ingest_if_written(&session).map_err(StepError::Index).err());
        if workspace.is_none() {
            match self.store.latest_workspace_snapshot(session.key(), session.cutoff()) {
                Ok(latest) => workspace = latest,
                Err(err) => failures.push(StepError::CaptureWorkspace(err.into())),
            }
        }
        let archive = self.store.archive_at(session.key(), session.cutoff());
        let trail = archive.and_then(|archive| archive.map(|archive| archive.artifact_trail()).transpose());
        let lost_context = match trail {
            Ok(trail) => Some(PostCompactContext {
                trail: trail.unwrap_or_default(),
                workspace,
            }),
            Err(err) => {
                failures.push(StepError::ListFiles(err.into()));
                None
            }
        };
        SessionStarted { lost_context, failures }
    }

    /// A harness can run a session's first hooks before it writes the transcript.
    fn ingest_if_written(&self, session: &BoundSession) -> Result<(), AppError> {
        if session.transcript_path().exists() {
            self.ingest(session)?;
        }
        Ok(())
    }

    /// The checkout as it is now, even if that can't be recorded.
    fn capture_workspace(&self, session: &BoundSession, cwd: &Path) -> (WorkspaceSnapshot, Option<StepError>) {
        let snapshot = git::observe_workspace(cwd);
        let recorded = self.store.record_workspace_snapshot(
            session.key(),
            session.transcript_path(),
            &snapshot,
            self.clock.as_ref(),
        );
        (
            snapshot,
            recorded.map_err(|err| StepError::CaptureWorkspace(err.into())).err(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{claude_session, make_app};
    use crate::{AppConfig, HookIdentity};
    use ctxctl_domain::{Clock, EffectStatus, ToolEffect};
    use std::fs;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tempfile::TempDir;

    #[test]
    fn only_a_session_that_lost_its_context_gets_its_files_back() {
        use SessionSource::{Clear, Compact, Other, Resume, Startup};

        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let claude = || claude_session("s1", &tmp.path().join("s1.jsonl"));
        let codex = || {
            let rollout = "rollout-2026-12-16T10-00-00-01a2a64c-1165-72c3-bb37-9a739ee1177b.jsonl";
            let identity = HookIdentity::Codex {
                rollout: tmp.path().join(rollout),
            };
            identity.bind().unwrap()
        };
        let harnesses: [(&dyn Fn() -> BoundSession, &[SessionSource]); 2] =
            [(&claude, &[Compact, Clear]), (&codex, &[Compact])];
        for (session, lost_after) in harnesses {
            for source in [Startup, Resume, Clear, Compact, Other] {
                let started = app.session_started(session(), source, None);
                assert_eq!(
                    started.lost_context.is_some(),
                    lost_after.contains(&source),
                    "{:?} {source:?}",
                    session()
                );
            }
        }
    }

    struct SettableClock(AtomicU64);
    impl Clock for SettableClock {
        fn now_unix_secs(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn a_session_gets_its_files_back_when_nothing_new_can_be_recorded() {
        let tmp = TempDir::new().unwrap();
        let clock = Arc::new(SettableClock(AtomicU64::new(1_700_000_000)));
        let app = CtxApp::open(AppConfig::rooted_at(tmp.path()), clock.clone()).unwrap();
        let transcript = tmp.path().join("s1.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl"),
        )
        .unwrap();
        let session = || claude_session("s1", &transcript);
        assert!(app.before_compaction(session(), None).is_empty());

        // SQLite has no integer this large, so each write that records the time fails.
        clock.0.store(u64::MAX, Ordering::Relaxed);
        let started = app.session_started(session(), SessionSource::Compact, Some(&tmp.path().join("gone")));
        let context = started.lost_context.unwrap();
        assert!(!context.trail.entries.is_empty());
        assert!(matches!(context.workspace, Some(WorkspaceSnapshot::Unavailable { .. })));
        assert!(
            matches!(
                started.failures[..],
                [StepError::CaptureWorkspace(_), StepError::Index(_)]
            ),
            "{:?}",
            started.failures
        );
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

        let [first, second] = [("s1", &t1), ("s2", &t2)].map(|(id, transcript)| {
            let session = claude_session(id, transcript);
            let started = app.session_started(session, SessionSource::Compact, Some(&repo));
            assert!(started.failures.is_empty(), "{:?}", started.failures);
            started.lost_context.unwrap()
        });
        assert!(matches!(first.workspace, Some(WorkspaceSnapshot::Dirty { .. })));
        assert_eq!(first.workspace, second.workspace);
        for (context, path) in [(first, "a.rs"), (second, "b.rs")] {
            assert_eq!(
                context.trail.entries,
                [ToolEffect::Edit {
                    path: path.into(),
                    status: EffectStatus::Attempted
                }]
            );
        }
    }

    #[test]
    fn meter_emits_at_most_once_per_turn() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_120);
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl"),
        )
        .unwrap();
        let session = || claude_session("s-meter", &transcript);

        let first = app.turn_started(session()).unwrap();
        assert_eq!(first.map(|meter| meter.turn), Some(1));

        // Second call on the same turn (e.g. concurrent hook) is suppressed.
        let second = app.turn_started(session()).unwrap();
        assert!(second.is_none());
    }
}
