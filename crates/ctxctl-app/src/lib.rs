//! Application use cases and port orchestration (`Ingest`, `Search`, `Read`, `Inspect`, `BindCall`).

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

pub mod config;
mod context_limits;
pub mod git;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ctxctl_domain::{
    ArtifactTrail, Clock, EventSeq, Harness, InspectDetail, InspectReport, MeterSnapshot, ModelCatalog, ReadCutoff,
    ReadPage, SearchHit, SearchQuery, SessionBindingError, SessionKey, WorkspaceSnapshot,
};
use ctxctl_store::{ArchiveStore, IngestOutcome, SessionRecord, StoreError};
use serde_json::Value;
use thiserror::Error;

pub use config::AppConfig;
pub use context_limits::{CodexConfig, CompactAt, ConfigFile, ContextLimits};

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

/// The session that a Claude Code hook fired in, and its transcript.
///
/// A subagent's hooks give its `agent_id` but the main session's `transcript_path`. The subagent's own
/// transcript may not exist yet, and that is never a reason to read the main session's instead.
pub fn claude_hook_session(session_id: &str, agent_id: Option<&str>, main_transcript: &Path) -> (SessionKey, PathBuf) {
    let agent_id = agent_id.filter(|id| !id.is_empty());
    let transcript = match agent_id {
        Some(id) => main_transcript
            .with_extension("")
            .join(format!("subagents/agent-{id}.jsonl")),
        None => main_transcript.to_path_buf(),
    };
    let key = SessionKey::Claude {
        session_id: session_id.to_string(),
        agent_id: agent_id.map(str::to_string),
    };
    (key, transcript)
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

    pub fn store(&self) -> &ArchiveStore {
        &self.store
    }

    /// Record a Claude Code `PreToolUse` binding so `ctxctl mcp` can join on `_meta["claudecode/toolUseId"]`.
    pub fn bind_claude_tool_call(
        &self,
        tool_use_id: &str,
        key: &SessionKey,
        transcript_path: &Path,
    ) -> Result<(), AppError> {
        self.store
            .record_call_binding(tool_use_id, key, transcript_path, self.clock.as_ref())?;
        Ok(())
    }

    /// Per-call MCP session resolution strictly from harness `_meta` (zero `cwd`/recency/env fallbacks).
    pub fn resolve_mcp_call(&self, meta: Option<&Value>) -> Result<(SessionKey, PathBuf), AppError> {
        let Some(obj) = meta.and_then(Value::as_object) else {
            return Err(AppError::Binding(SessionBindingError::MissingMetadata(Harness::Claude)));
        };

        // 1. Codex: `_meta["threadId"]` directly (verified live on codex 0.178.0).
        if let Some(thread_id) = obj.get("threadId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let key = SessionKey::Codex {
                thread_id: thread_id.to_string(),
            };
            let path = self.resolve_codex_transcript(&key, thread_id)?;
            return Ok((key, path));
        }

        // 2. Antigravity (`agy`): `_meta["antigravity.google/conversation_id"]` + `artifacts_dir` (verified live on agy 1.5.32).
        if let Some(conv_id) = obj
            .get("antigravity.google/conversation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let key = SessionKey::Agy {
                conversation_id: conv_id.to_string(),
            };
            let base = obj
                .get("antigravity.google/artifacts_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| self.config.agy_data_dir.join("brain").join(conv_id));
            let full = base.join(".system_generated/logs/transcript_full.jsonl");
            let compact = base.join(".system_generated/logs/transcript.jsonl");
            let path = if full.exists() {
                full
            } else if compact.exists() {
                compact
            } else {
                return Err(AppError::TranscriptNotFound(key.canonical_id()));
            };
            return Ok((key, path));
        }

        // 3. Claude Code: `_meta["claudecode/toolUseId"]` joined against `PreToolUse` binding (verified live on claude 2.1.348).
        if let Some(tool_use_id) = obj
            .get("claudecode/toolUseId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let binding = self
                .store
                .lookup_call_binding(tool_use_id)?
                .ok_or_else(|| AppError::Binding(SessionBindingError::UnregisteredToolCall(tool_use_id.to_string())))?;
            return Ok((binding.session_key, binding.transcript_path));
        }

        Err(AppError::Binding(SessionBindingError::MissingMetadata(Harness::Claude)))
    }

    fn resolve_codex_transcript(&self, key: &SessionKey, thread_id: &str) -> Result<PathBuf, AppError> {
        if let Some(rec) = self.store.get_session(key)?
            && rec.transcript_path.exists()
        {
            return Ok(rec.transcript_path);
        }
        let sessions_root = self.config.codex_home.join("sessions");
        if let Some(found) = find_file_containing(&sessions_root, thread_id, "jsonl") {
            return Ok(found);
        }
        Err(AppError::TranscriptNotFound(key.canonical_id()))
    }

    pub fn ingest(&self, key: &SessionKey, transcript_path: &Path) -> Result<IngestOutcome, AppError> {
        Ok(self.store.ingest_session(key, transcript_path, self.clock.as_ref())?)
    }

    pub fn inspect(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        detail: InspectDetail,
        limit: Option<usize>,
        cutoff: ReadCutoff,
    ) -> Result<InspectReport, AppError> {
        self.store.ingest_session(key, transcript_path, self.clock.as_ref())?;
        let lim = limit.unwrap_or(self.config.limits.default_inspect_limit);
        let mut report = self.store.inspect(key, detail, lim, cutoff, &self.catalog)?;
        let limits = &self.config.context_limits;
        report.context_window = limits.window(key.harness(), report.context_window);
        report.compaction_limit = limits.compaction(key.harness(), report.model.as_deref(), report.context_window);
        Ok(report)
    }

    pub fn search(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        query: &SearchQuery,
    ) -> Result<Vec<SearchHit>, AppError> {
        self.store.ingest_session(key, transcript_path, self.clock.as_ref())?;
        Ok(self.store.search(key, query, self.config.limits)?)
    }

    pub fn read(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        seq: EventSeq,
        cursor: Option<&str>,
        max_chars: Option<usize>,
        cutoff: ReadCutoff,
    ) -> Result<ReadPage, AppError> {
        self.store.ingest_session(key, transcript_path, self.clock.as_ref())?;
        let lim = max_chars.unwrap_or(self.config.limits.default_read_max_chars);
        Ok(self.store.read_event(key, seq, cursor, lim, cutoff)?)
    }

    pub fn capture_workspace_snapshot(&self, key: &SessionKey, cwd: &Path) -> Result<WorkspaceSnapshot, AppError> {
        let snap = git::observe_workspace(cwd);
        self.store.record_workspace_snapshot(key, &snap, self.clock.as_ref())?;
        Ok(snap)
    }

    /// Render the factual meter line at most once per turn (guards against duplicate hook fires).
    pub fn emit_meter_if_new_turn(&self, key: &SessionKey, transcript_path: &Path) -> Result<Option<String>, AppError> {
        // A harness can run a session's first hooks before it writes the transcript.
        if !transcript_path.exists() {
            return Ok(None);
        }
        self.store.ingest_session(key, transcript_path, self.clock.as_ref())?;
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
        let snap = MeterSnapshot {
            turn: inputs.usage.turns,
            context_tokens: last.context_tokens,
            context_window,
            compaction_limit,
            cumulative: inputs.usage.cumulative,
            estimated_cost_usd,
            elapsed_secs,
        };
        Ok(Some(snap.render_line()))
    }

    /// Build post-compaction injection text carrying the pure session `ArtifactTrail`,
    /// latest shared `WorkspaceSnapshot`, and a 1-line archive lookup pointer.
    pub fn format_post_compact_context(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        cwd: Option<&Path>,
    ) -> Result<String, AppError> {
        if transcript_path.exists() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "what the archive already holds is still worth handing back"
            )]
            let _ = self.store.ingest_session(key, transcript_path, self.clock.as_ref());
        }
        let trail = self.store.artifact_trail(key, ReadCutoff::Live)?;
        let ws = match cwd {
            Some(dir) => Some(self.capture_workspace_snapshot(key, dir)?),
            None => self.store.latest_workspace_snapshot(key, None)?,
        };

        let mut footer = Vec::new();
        if let Some(snap) = ws {
            footer.push(format!(
                "Workspace Snapshot (shared checkout, not attributed to this session): {}",
                format_workspace(&snap)
            ));
        }
        footer.push(
            "Earlier turns remain searchable in your session archive — use context_search and context_read instead of guessing."
                .to_string(),
        );

        let mut lines = vec!["[ctxctl post-compaction state]".to_string()];
        if !trail.entries.is_empty() {
            lines.push("Session Artifact Trail (tool effects from this session only):".to_string());
            let limits = self.config.limits;
            let used: usize = lines.iter().chain(&footer).map(|l| l.len().saturating_add(1)).sum();
            lines.extend(trail.render_within(
                limits.post_compact_max_bytes.saturating_sub(used),
                limits.post_compact_max_reads,
                limits.post_compact_max_execs,
            ));
        }
        lines.extend(footer);
        Ok(lines.join("\n"))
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

    pub fn artifact_trail(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<ArtifactTrail, AppError> {
        Ok(self.store.artifact_trail(key, cutoff)?)
    }
}

fn format_workspace(snap: &WorkspaceSnapshot) -> String {
    match snap {
        WorkspaceSnapshot::Clean { branch, head } => {
            format!("clean ({} @ {head})", branch.as_deref().unwrap_or("unknown"))
        }
        WorkspaceSnapshot::Dirty {
            branch,
            head,
            changed_paths,
        } => format!(
            "dirty ({} @ {head}, {} changed: {})",
            branch.as_deref().unwrap_or("unknown"),
            changed_paths.len(),
            changed_paths.iter().take(8).cloned().collect::<Vec<_>>().join(", ")
        ),
        WorkspaceSnapshot::Detached { head, dirty } => {
            format!("detached @ {head} (dirty={dirty})")
        }
        WorkspaceSnapshot::OperationInProgress { operation } => format!("git {operation} in progress"),
        WorkspaceSnapshot::NotARepo => "not a git repository".into(),
        WorkspaceSnapshot::Unavailable { reason } => format!("unavailable: {reason}"),
    }
}

fn find_file_containing(root: &Path, needle: &str, ext: &str) -> Option<PathBuf> {
    if !root.exists() {
        return None;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some(ext)
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(needle))
            {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_domain::{EffectStatus, PolicyLimits, SearchMode, ToolEffect};
    use serde_json::json;
    use std::process::Command;
    use tempfile::TempDir;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            self.0
        }
    }

    fn make_app(tmp: &TempDir, now: u64) -> CtxApp {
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
            let key = SessionKey::Claude {
                session_id: model.into(),
                agent_id: None,
            };
            let line = app.emit_meter_if_new_turn(&key, &path).unwrap().unwrap();
            let report = app
                .inspect(&key, &path, InspectDetail::Summary, None, ReadCutoff::Live)
                .unwrap();
            assert_eq!(report.context_window, Some(window));
            let percent = 26_214 * 100 / window;
            assert!(line.contains(&format!("({percent}% of window)")), "{line}");
        }
    }

    #[test]
    fn every_hook_in_a_claude_subagent_leads_to_the_transcript_it_names_when_it_stops() {
        let hooks: Vec<Value> = include_str!("../../../tests/fixtures/claude_subagent_hooks.jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Only `SubagentStop`, which ctxctl doesn't register, says where the subagent's transcript is.
        let own = hooks
            .iter()
            .find_map(|hook| hook["agent_transcript_path"].as_str())
            .unwrap();
        for hook in &hooks {
            let (_, transcript) = claude_hook_session(
                hook["session_id"].as_str().unwrap(),
                hook["agent_id"].as_str(),
                Path::new(hook["transcript_path"].as_str().unwrap()),
            );
            assert_eq!(transcript, Path::new(own), "{}", hook["hook_event_name"]);
        }
    }

    #[test]
    fn interleaved_mcp_calls_across_harnesses_and_teammates_stay_strictly_isolated() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);

        // 1. Two Claude sessions (parent + in-process teammate) sharing one cwd.
        let cc_parent = tmp.path().join("cc_parent.jsonl");
        let cc_mate = tmp.path().join("cc_mate.jsonl");
        fs::write(
            &cc_parent,
            "{\"type\":\"user\",\"origin\":{\"kind\":\"human\"},\"message\":{\"role\":\"user\",\"content\":\"parent secret alpha\"}}\n",
        )
        .unwrap();
        fs::write(
            &cc_mate,
            "{\"type\":\"user\",\"origin\":{\"kind\":\"human\"},\"message\":{\"role\":\"user\",\"content\":\"teammate secret beta\"}}\n",
        )
        .unwrap();
        for (tool_use_id, agent_id, transcript) in [
            ("toolu_parent", None, &cc_parent),
            ("toolu_mate", Some("agent-2"), &cc_mate),
        ] {
            let key = SessionKey::Claude {
                session_id: "s1".into(),
                agent_id: agent_id.map(str::to_string),
            };
            app.bind_claude_tool_call(tool_use_id, &key, transcript).unwrap();
        }

        // 2. Codex thread discovered under codex_home/sessions.
        let cx_dir = tmp.path().join("codex/sessions/2026/12/16");
        fs::create_dir_all(&cx_dir).unwrap();
        let cx_file = cx_dir.join("rollout-2026-12-16-thread-abc.jsonl");
        fs::write(&cx_file, include_str!("../../../tests/fixtures/codex_sample.jsonl")).unwrap();

        // 3. Agy conversation resolved from artifacts_dir.
        let agy_logs = tmp.path().join("agy/brain/conv-xyz/.system_generated/logs");
        fs::create_dir_all(&agy_logs).unwrap();
        fs::write(
            agy_logs.join("transcript_full.jsonl"),
            include_str!("../../../tests/fixtures/agy_sample.jsonl"),
        )
        .unwrap();

        // Interleave resolves on the single CtxApp instance.
        let (k_p, p_p) = app
            .resolve_mcp_call(Some(&json!({"claudecode/toolUseId": "toolu_parent"})))
            .unwrap();
        let (k_m, p_m) = app
            .resolve_mcp_call(Some(&json!({"claudecode/toolUseId": "toolu_mate"})))
            .unwrap();
        let (k_cx, p_cx) = app.resolve_mcp_call(Some(&json!({"threadId": "thread-abc"}))).unwrap();
        let (k_agy, p_agy) = app
            .resolve_mcp_call(Some(&json!({
                "antigravity.google/conversation_id": "conv-xyz",
                "antigravity.google/artifacts_dir": tmp.path().join("agy/brain/conv-xyz")
            })))
            .unwrap();

        // Parent sees alpha, never beta.
        let p_hits = app
            .search(
                &k_p,
                &p_p,
                &SearchQuery {
                    query: "beta".into(),
                    mode: SearchMode::Literal,
                    provenance: None,
                    limit: 5,
                    cutoff: ReadCutoff::Live,
                },
            )
            .unwrap();
        assert!(p_hits.is_empty());

        let m_hits = app
            .search(
                &k_m,
                &p_m,
                &SearchQuery {
                    query: "beta".into(),
                    mode: SearchMode::Literal,
                    provenance: None,
                    limit: 5,
                    cutoff: ReadCutoff::Live,
                },
            )
            .unwrap();
        assert_eq!(m_hits.len(), 1);

        let cx_hits = app
            .search(
                &k_cx,
                &p_cx,
                &SearchQuery {
                    query: "src/client.rs".into(),
                    mode: SearchMode::Literal,
                    provenance: None,
                    limit: 5,
                    cutoff: ReadCutoff::Live,
                },
            )
            .unwrap();
        assert!(!cx_hits.is_empty());

        let agy_hits = app
            .search(
                &k_agy,
                &p_agy,
                &SearchQuery {
                    query: "panic paths".into(),
                    mode: SearchMode::Literal,
                    provenance: None,
                    limit: 5,
                    cutoff: ReadCutoff::Live,
                },
            )
            .unwrap();
        assert!(!agy_hits.is_empty());

        // Missing metadata fails closed — never falls back to cwd.
        let err = app.resolve_mcp_call(Some(&json!({}))).unwrap_err();
        assert!(matches!(
            err,
            AppError::Binding(SessionBindingError::MissingMetadata(_))
        ));
    }

    #[test]
    fn a_codex_call_reads_only_the_rollout_of_its_own_thread() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let day = tmp.path().join("codex/sessions/2026/12/16");
        fs::create_dir_all(&day).unwrap();
        for name in [
            "rollout-thread-a.jsonl",
            "rollout-thread-b.jsonl",
            "rollout-thread-c.jsonl.zst",
        ] {
            fs::write(day.join(name), "").unwrap();
        }
        let resolve = |thread_id: &str| app.resolve_mcp_call(Some(&json!({"threadId": thread_id})));

        for thread_id in ["thread-a", "thread-b"] {
            let (_, rollout) = resolve(thread_id).unwrap();
            assert_eq!(rollout, day.join(format!("rollout-{thread_id}.jsonl")));
        }
        for thread_id in ["thread-c", "thread-d"] {
            assert!(matches!(resolve(thread_id), Err(AppError::TranscriptNotFound(_))));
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

        let k1 = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        let k2 = SessionKey::Claude {
            session_id: "s2".into(),
            agent_id: None,
        };
        app.ingest(&k1, &t1).unwrap();
        app.ingest(&k2, &t2).unwrap();
        let snap = app.capture_workspace_snapshot(&k1, &repo).unwrap();
        assert!(matches!(snap, WorkspaceSnapshot::Dirty { .. }));

        let trail1 = app.artifact_trail(&k1, ReadCutoff::Live).unwrap();
        let trail2 = app.artifact_trail(&k2, ReadCutoff::Live).unwrap();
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
    fn a_long_session_s_files_fit_in_what_a_hook_may_print() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let transcript = tmp.path().join("s1.jsonl");
        let rows = ["Edit", "Read"].map(|tool| {
            let calls = (0..400).map(|n| {
                json!({"type": "tool_use", "id": format!("{tool}{n}"), "name": tool,
                    "input": {"file_path": format!("/repo/crates/some-crate/src/module/{tool}_{n}.rs")}})
            });
            let content: Vec<_> = calls.collect();
            format!(
                "{}\n",
                json!({"type": "assistant", "message": {"role": "assistant", "content": content}})
            )
        });
        fs::write(&transcript, rows.concat()).unwrap();
        let key = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };

        let message = app
            .format_post_compact_context(&key, &transcript, Some(tmp.path()))
            .unwrap();
        assert!(
            message.contains("Edit_399.rs") && message.contains("Read_399.rs"),
            "{message}"
        );
        // Past this, Claude Code and Codex show the agent only a preview.
        assert!(message.len() < 10_000, "{}", message.len());
    }

    #[test]
    fn meter_emits_at_most_once_per_turn() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_120);
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(&transcript, include_str!("../../../tests/fixtures/claude_sample.jsonl")).unwrap();
        let key = SessionKey::Claude {
            session_id: "s-meter".into(),
            agent_id: None,
        };

        let first = app.emit_meter_if_new_turn(&key, &transcript).unwrap();
        assert!(first.is_some());
        assert!(first.unwrap().starts_with("[ctx] turn 1 (last) |"));

        // Second call on the same turn (e.g. concurrent hook) is suppressed.
        let second = app.emit_meter_if_new_turn(&key, &transcript).unwrap();
        assert!(second.is_none());
    }
}
