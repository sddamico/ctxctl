//! Decides which session a tool call or a hook belongs to, and which transcript is that session's. It is
//! the only code that knows where each harness keeps its transcripts.

use std::fs;
use std::path::{Path, PathBuf};

use ctxctl_domain::{Harness, ReadCutoff, RedactedName, ReportedWindow, SessionBindingError, SessionKey};
use ctxctl_store::codex_cwd;
use ctxctl_transcript::{codex_rewind_id, codex_thread_id};

use crate::{AppConfig, AppError, CtxApp};

/// Claude Code keeps a session's subagents beside its transcript: `<session>/subagents/agent-<id>.jsonl`.
const SUBAGENTS: &str = "subagents";
const SUBAGENT_PREFIX: &str = "agent-";

/// What a harness says about a tool call.
#[derive(Debug)]
pub enum CallIdentity {
    /// The `PreToolUse` hook recorded which session made this call.
    ClaudeToolUse {
        tool_use_id: String,
    },
    CodexThread {
        thread_id: String,
    },
    AgyConversation {
        conversation_id: String,
        artifacts_dir: Option<PathBuf>,
    },
}

/// What a harness says about the session that a hook runs in.
#[derive(Debug)]
pub enum HookIdentity {
    /// A subagent's hooks give its `agent_id`, but the main session's transcript.
    Claude {
        session_id: String,
        agent_id: Option<String>,
        main_transcript: PathBuf,
        /// A subagent's hooks report the subagent's.
        window: Option<ReportedWindow>,
    },
    /// Codex's hooks give the root session's ID, so only the rollout's name says which thread this is.
    Codex { rollout: PathBuf },
    Agy {
        conversation_id: String,
        artifacts_dir: PathBuf,
    },
}

/// One session for every call that a server answers, so that an eval can replay it.
#[derive(Clone, Debug)]
pub struct PinnedSession {
    pub key: SessionKey,
    pub transcript_path: PathBuf,
    pub cutoff: ReadCutoff,
    /// The harness that reads the results, when it isn't the session's own.
    pub reader: Option<Harness>,
}

/// A session and the transcript that is its own. Every use case that reads an archive takes one, and
/// only this module makes them, because indexing another session's transcript replaces the archive.
///
/// It isn't `Clone`, and use cases take it by value, so a handler can run only one of them on it. One that
/// needs two is missing a use case.
#[derive(Debug, PartialEq, Eq)]
pub struct BoundSession {
    key: SessionKey,
    transcript_path: PathBuf,
    cutoff: ReadCutoff,
    reader: Harness,
    reported_window: Option<ReportedWindow>,
}

impl BoundSession {
    fn live(key: SessionKey, transcript_path: PathBuf) -> Self {
        Self {
            reader: key.harness(),
            key,
            transcript_path,
            cutoff: ReadCutoff::Live,
            reported_window: None,
        }
    }

    fn with_window(self, reported_window: Option<ReportedWindow>) -> Self {
        Self {
            reported_window,
            ..self
        }
    }

    pub(crate) fn key(&self) -> &SessionKey {
        &self.key
    }

    /// The file may not exist yet: a harness can run a session's first hooks before it writes one.
    pub(crate) fn transcript_path(&self) -> &Path {
        &self.transcript_path
    }

    pub(crate) fn cutoff(&self) -> ReadCutoff {
        self.cutoff
    }

    /// The window that the harness reported with this call or hook.
    pub(crate) fn reported_window(&self) -> Option<&ReportedWindow> {
        self.reported_window.as_ref()
    }

    /// The harness that shows the results to its model.
    pub fn reader(&self) -> Harness {
        self.reader
    }
}

impl PinnedSession {
    pub fn bind(self) -> BoundSession {
        BoundSession {
            reader: self.reader.unwrap_or(self.key.harness()),
            key: self.key,
            transcript_path: self.transcript_path,
            cutoff: self.cutoff,
            reported_window: None,
        }
    }
}

impl HookIdentity {
    pub fn bind(self) -> Result<BoundSession, SessionBindingError> {
        match self {
            Self::Claude {
                session_id,
                agent_id,
                main_transcript,
                window,
            } => {
                let agent_id = agent_id.filter(|id| !id.is_empty());
                let transcript = match &agent_id {
                    Some(id) => {
                        #[expect(clippy::disallowed_macros, reason = "it names a file")]
                        let name = format!("{SUBAGENT_PREFIX}{id}.jsonl");
                        main_transcript.with_extension("").join(SUBAGENTS).join(name)
                    }
                    None => main_transcript,
                };
                Ok(BoundSession::live(SessionKey::Claude { session_id, agent_id }, transcript).with_window(window))
            }
            Self::Codex { rollout } => {
                let thread_id =
                    codex_thread_id(&rollout).ok_or_else(|| SessionBindingError::UnnamedRollout(rollout.clone()))?;
                Ok(BoundSession::live(SessionKey::Codex { thread_id }, rollout))
            }
            Self::Agy {
                conversation_id,
                artifacts_dir,
            } => Ok(BoundSession::live(
                SessionKey::Agy { conversation_id },
                agy_transcript(&artifacts_dir),
            )),
        }
    }
}

impl CtxApp {
    /// The session that made a tool call, or an error. It never falls back to a guess.
    pub fn bind_call(&self, identity: CallIdentity) -> Result<BoundSession, AppError> {
        match identity {
            CallIdentity::ClaudeToolUse { tool_use_id } => {
                let binding = self
                    .store
                    .lookup_call_binding(&tool_use_id)?
                    .ok_or(SessionBindingError::UnregisteredToolCall(tool_use_id))?;
                Ok(BoundSession::live(binding.session_key, binding.transcript_path)
                    .with_window(binding.reported_window))
            }
            CallIdentity::CodexThread { thread_id } => {
                let key = SessionKey::Codex { thread_id };
                let rollout = self.codex_rollout(&key)?;
                written(key, rollout)
            }
            CallIdentity::AgyConversation {
                conversation_id,
                artifacts_dir,
            } => {
                let dir =
                    artifacts_dir.unwrap_or_else(|| transcripts_dir(&self.config, Harness::Agy).join(&conversation_id));
                written(SessionKey::Agy { conversation_id }, Some(agy_transcript(&dir)))
            }
        }
    }

    /// Records which session made a Claude Code tool call, because the call itself doesn't say.
    pub fn bind_claude_tool_call(&self, tool_use_id: &str, session: BoundSession) -> Result<(), AppError> {
        Ok(self.store.record_call_binding(
            tool_use_id,
            &session.key,
            &session.transcript_path,
            session.reported_window(),
            self.clock.as_ref(),
        )?)
    }

    fn codex_rollout(&self, key: &SessionKey) -> Result<Option<PathBuf>, AppError> {
        let is_its_own = |path: &PathBuf| codex_key(path).as_ref() == Some(key);
        let known = self.store.get_session(key)?.map(|session| session.transcript_path);
        // Codex goes on in a new one after a rewind. Of two paths to the same one, the last counts, which is the one
        // that the hooks name.
        Ok(files_under(&transcripts_dir(&self.config, Harness::Codex))
            .chain(known.filter(|path| path.exists()))
            .filter(is_its_own)
            .max_by(|a, b| codex_rewind_id(a).cmp(&codex_rewind_id(b))))
    }
}

fn written(key: SessionKey, transcript: Option<PathBuf>) -> Result<BoundSession, AppError> {
    match transcript.filter(|path| path.exists()) {
        Some(path) => Ok(BoundSession::live(key, path)),
        None => Err(AppError::TranscriptNotFound(key.canonical_id())),
    }
}

/// `transcript.jsonl` truncates fields, so it is used only where agy wrote no full one.
fn agy_transcript(artifacts_dir: &Path) -> PathBuf {
    let logs = artifacts_dir.join(".system_generated/logs");
    let full = logs.join("transcript_full.jsonl");
    let short = logs.join("transcript.jsonl");
    if !full.exists() && short.exists() { short } else { full }
}

/// A transcript on this machine, whether or not ctxctl has indexed it.
#[derive(Clone, Debug)]
pub struct LocalTranscript {
    pub key: SessionKey,
    pub path: PathBuf,
    /// Claude Code keeps a directory for each project. The transcripts directly in it are the project's own
    /// sessions, and those further down belong to subagents and Remote Control.
    pub claude_project_dir: Option<PathBuf>,
}

impl LocalTranscript {
    /// The directory that a Codex session started in. It is read from the transcript, unlike the rest.
    pub fn codex_cwd(&self) -> Option<RedactedName> {
        match self.key {
            SessionKey::Codex { .. } => codex_cwd(&self.path),
            SessionKey::Claude { .. } | SessionKey::Agy { .. } => None,
        }
    }
}

/// Every session's transcript that the harnesses have kept, in no particular order.
pub fn local_transcripts(config: &AppConfig) -> Vec<LocalTranscript> {
    let dir = |harness| transcripts_dir(config, harness);
    let claude = entries(&dir(Harness::Claude)).flat_map(|project| {
        files_under(&project).filter_map(move |path| {
            Some(LocalTranscript {
                key: claude_key(&path)?,
                path,
                claude_project_dir: Some(project.clone()),
            })
        })
    });
    let codex = files_under(&dir(Harness::Codex)).filter_map(|path| Some((codex_key(&path)?, path)));
    let agy = entries(&dir(Harness::Agy)).filter_map(|artifacts_dir| {
        let conversation_id = artifacts_dir.file_name()?.to_str()?.to_string();
        let path = agy_transcript(&artifacts_dir);
        path.exists().then_some((SessionKey::Agy { conversation_id }, path))
    });
    let elsewhere = codex.chain(agy).map(|(key, path)| LocalTranscript {
        key,
        path,
        claude_project_dir: None,
    });
    claude.chain(elsewhere).collect()
}

fn transcripts_dir(config: &AppConfig, harness: Harness) -> PathBuf {
    match harness {
        Harness::Claude => config.claude_config_dir.join("projects"),
        Harness::Codex => config.codex_home.join("sessions"),
        Harness::Agy => config.agy_data_dir.join("brain"),
    }
}

/// The session that `HookIdentity::Claude` binds to this transcript.
fn claude_key(transcript: &Path) -> Option<SessionKey> {
    let name = jsonl_name(transcript)?;
    let dir = transcript.parent()?;
    let agent_id = name
        .strip_prefix(SUBAGENT_PREFIX)
        .filter(|_| dir.file_name().is_some_and(|dir| dir == SUBAGENTS));
    let session_id = match agent_id {
        Some(_) => dir.parent()?.file_name()?.to_str()?,
        None => name,
    };
    Some(SessionKey::Claude {
        session_id: session_id.into(),
        agent_id: agent_id.map(str::to_string),
    })
}

fn codex_key(rollout: &Path) -> Option<SessionKey> {
    jsonl_name(rollout)?;
    codex_thread_id(rollout).map(|thread_id| SessionKey::Codex { thread_id })
}

fn jsonl_name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()?.strip_suffix(".jsonl")
}

fn files_under(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let mut unread: Vec<PathBuf> = entries(dir).collect();
    std::iter::from_fn(move || {
        loop {
            let path = unread.pop()?;
            if !path.is_dir() {
                return Some(path);
            }
            unread.extend(entries(&path));
        }
    })
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchRequest;
    use crate::tests::make_app;
    use ctxctl_domain::SearchMode;
    use serde_json::Value;
    use tempfile::TempDir;

    const THREADS: [&str; 4] = [
        "01a2a64c-1165-72c3-bb37-9a739ee1177b",
        "01a2a64c-1cca-7a93-a801-77a3e15cebac",
        "01a2a64c-2222-7a93-a801-77a3e15cebac",
        "01a2a64c-3333-7a93-a801-77a3e15cebac",
    ];

    fn claude_hook(session_id: &str, agent_id: Option<&str>, main_transcript: &Path) -> BoundSession {
        let identity = HookIdentity::Claude {
            session_id: session_id.into(),
            agent_id: agent_id.map(str::to_string),
            main_transcript: main_transcript.into(),
            window: None,
        };
        identity.bind().unwrap()
    }

    fn claude_call(tool_use_id: &str) -> CallIdentity {
        CallIdentity::ClaudeToolUse {
            tool_use_id: tool_use_id.into(),
        }
    }

    fn codex_call(thread_id: &str) -> CallIdentity {
        CallIdentity::CodexThread {
            thread_id: thread_id.into(),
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
            let session = claude_hook(
                hook["session_id"].as_str().unwrap(),
                hook["agent_id"].as_str(),
                Path::new(hook["transcript_path"].as_str().unwrap()),
            );
            assert_eq!(session.transcript_path(), Path::new(own), "{}", hook["hook_event_name"]);
        }
    }

    #[test]
    fn a_claude_tool_call_binds_to_the_agent_that_made_it() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let main = tmp.path().join("s1.jsonl");
        let sub = tmp.path().join("s1/subagents/agent-2.jsonl");
        for (tool_use_id, agent_id, bound_agent, transcript) in [
            ("toolu_main", None, None, &main),
            ("toolu_blank", Some(""), None, &main),
            ("toolu_sub", Some("2"), Some("2"), &sub),
        ] {
            app.bind_claude_tool_call(tool_use_id, claude_hook("s1", agent_id, &main))
                .unwrap();
            let bound = app.bind_call(claude_call(tool_use_id)).unwrap();
            let key = SessionKey::Claude {
                session_id: "s1".into(),
                agent_id: bound_agent.map(str::to_string),
            };
            assert_eq!((bound.key(), bound.transcript_path()), (&key, transcript.as_path()));
        }
        assert!(matches!(
            app.bind_call(claude_call("toolu_other")),
            Err(AppError::Binding(SessionBindingError::UnregisteredToolCall(_)))
        ));
    }

    #[test]
    fn interleaved_mcp_calls_across_harnesses_and_teammates_stay_strictly_isolated() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);

        // Two Claude Code sessions, one of them the other's teammate.
        let parent = tmp.path().join("s1.jsonl");
        let teammate = tmp.path().join("s1/subagents/agent-2.jsonl");
        fs::create_dir_all(teammate.parent().unwrap()).unwrap();
        for (transcript, prompt) in [(&parent, "parent secret alpha"), (&teammate, "teammate secret beta")] {
            let row = serde_json::json!({
                "type": "user", "origin": {"kind": "human"}, "message": {"role": "user", "content": prompt}
            });
            fs::write(transcript, format!("{row}\n")).unwrap();
        }
        for (tool_use_id, agent_id) in [("toolu_parent", None), ("toolu_mate", Some("2"))] {
            app.bind_claude_tool_call(tool_use_id, claude_hook("s1", agent_id, &parent))
                .unwrap();
        }

        let [thread, ..] = THREADS;
        let day = tmp.path().join("codex/sessions/2026/12/16");
        fs::create_dir_all(&day).unwrap();
        fs::write(
            day.join(format!("rollout-2026-12-16T10-00-00-{thread}.jsonl")),
            include_str!("../../../tests/fixtures/transcripts/codex_sample.jsonl"),
        )
        .unwrap();

        let artifacts_dir = tmp.path().join("agy/brain/conv-xyz");
        let logs = artifacts_dir.join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript_full.jsonl"),
            include_str!("../../../tests/fixtures/transcripts/agy_sample.jsonl"),
        )
        .unwrap();
        let agy_call = |artifacts_dir: Option<&Path>| CallIdentity::AgyConversation {
            conversation_id: "conv-xyz".into(),
            artifacts_dir: artifacts_dir.map(Path::to_path_buf),
        };

        let calls = || {
            [
                claude_call("toolu_parent"),
                claude_call("toolu_mate"),
                codex_call(thread),
                agy_call(Some(&artifacts_dir)),
                agy_call(None),
            ]
        };
        for (text, said_in) in [
            ("secret alpha", [true, false, false, false, false]),
            ("secret beta", [false, true, false, false, false]),
            ("src/client.rs", [false, false, true, false, false]),
            ("panic paths", [false, false, false, true, true]),
        ] {
            let found = calls().map(|identity| {
                let request = SearchRequest {
                    query: text.into(),
                    mode: SearchMode::Literal,
                    provenance: None,
                    limit: None,
                };
                let session = app.bind_call(identity).unwrap();
                !app.search(session, request).unwrap().hits.is_empty()
            });
            assert_eq!(found, said_in, "{text}");
        }
    }

    #[test]
    fn a_codex_call_reads_only_the_rollout_of_its_own_thread() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let day = tmp.path().join("codex/sessions/2026/12/16");
        fs::create_dir_all(&day).unwrap();
        let [a, b, compressed, missing] = THREADS;
        let rollout = |thread_id: &str| day.join(format!("rollout-2026-12-16T10-00-00-{thread_id}.jsonl"));
        for path in [
            rollout(a),
            rollout(b),
            rollout(compressed).with_extension("jsonl.zst"),
            // Named after a thread without being its rollout.
            day.join(format!("{missing}-notes.jsonl")),
        ] {
            fs::write(path, "").unwrap();
        }

        for thread_id in [a, b] {
            let session = app.bind_call(codex_call(thread_id)).unwrap();
            assert_eq!(session.transcript_path(), rollout(thread_id));
            let hook = HookIdentity::Codex {
                rollout: rollout(thread_id),
            };
            assert_eq!(hook.bind(), Ok(session));
        }
        for thread_id in [compressed, missing] {
            assert!(matches!(
                app.bind_call(codex_call(thread_id)),
                Err(AppError::TranscriptNotFound(_))
            ));
        }
        let unnamed = HookIdentity::Codex {
            rollout: day.join("rollout.jsonl"),
        };
        assert!(matches!(unnamed.bind(), Err(SessionBindingError::UnnamedRollout(_))));
    }

    #[test]
    fn a_codex_call_goes_to_the_rollout_that_codex_went_on_in_after_a_rewind() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let [thread, rewound, rewound_again, ..] = THREADS;
        for name in [
            format!("16/rollout-2026-12-16T23-00-00-{thread}.jsonl"),
            format!("17/rollout-2026-12-17T00-10-00-{thread}_{rewound}.jsonl"),
            // In a time zone further west.
            format!("16/rollout-2026-12-16T21-20-00-{thread}_{rewound_again}.jsonl"),
        ] {
            let rollout = tmp.path().join("codex/sessions/2026/12").join(name);
            fs::create_dir_all(rollout.parent().unwrap()).unwrap();
            fs::write(&rollout, "").unwrap();
            let session = app.bind_call(codex_call(thread)).unwrap();
            assert_eq!(session.transcript_path(), rollout);
        }
    }

    #[test]
    fn an_agy_hook_and_call_read_the_same_transcript() {
        let tmp = TempDir::new().unwrap();
        let app = make_app(&tmp, 1_700_000_000);
        let artifacts_dir = tmp.path().join("agy/brain/c1");
        let logs = artifacts_dir.join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let hook = || {
            let identity = HookIdentity::Agy {
                conversation_id: "c1".into(),
                artifacts_dir: artifacts_dir.clone(),
            };
            identity.bind().unwrap()
        };
        let call = || {
            app.bind_call(CallIdentity::AgyConversation {
                conversation_id: "c1".into(),
                artifacts_dir: Some(artifacts_dir.clone()),
            })
        };

        assert_eq!(hook().transcript_path(), logs.join("transcript_full.jsonl"));
        assert!(matches!(call(), Err(AppError::TranscriptNotFound(_))));
        for name in ["transcript.jsonl", "transcript_full.jsonl"] {
            fs::write(logs.join(name), "").unwrap();
            assert_eq!(hook().transcript_path(), logs.join(name));
            assert_eq!(call().unwrap(), hook());
        }
    }

    #[test]
    fn every_local_transcript_is_listed_under_the_session_that_its_hooks_bind() {
        let tmp = TempDir::new().unwrap();
        let config = AppConfig::rooted_at(tmp.path());
        let project = tmp.path().join("claude/projects/-work-app");
        let day = tmp.path().join("codex/sessions/2026/12/16");
        let brain = tmp.path().join("agy/brain");
        let remote = project.join("s1/remote-control/s2.jsonl");
        let rollout = day.join(format!("rollout-2026-12-16T10-00-00-{}.jsonl", THREADS[0]));
        let agy_logs = |conversation: &str| brain.join(conversation).join(".system_generated/logs");
        let agy_hook = |conversation: &str| HookIdentity::Agy {
            conversation_id: conversation.into(),
            artifacts_dir: brain.join(conversation),
        };
        for path in [
            project.join("s1.jsonl"),
            project.join("s1/subagents/agent-a1.jsonl"),
            remote.clone(),
            project.join("s1/remote-control/s2/subagents/agent-a2.jsonl"),
            rollout.clone(),
            agy_logs("c1").join("transcript_full.jsonl"),
            agy_logs("c1").join("transcript.jsonl"),
            agy_logs("c2").join("transcript.jsonl"),
            // Files that are nobody's transcript.
            project.join("s1/tool-results/output.txt"),
            rollout.with_extension("jsonl.zst"),
            rollout.with_extension("txt"),
            day.join("notes.jsonl"),
            agy_logs("c1").join("chunks/transcript_full/00000000.jsonl"),
            agy_logs("c3").join("chunks/transcript/00000000.jsonl"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }

        let mut bound = [
            claude_hook("s1", None, &project.join("s1.jsonl")),
            claude_hook("s1", Some("a1"), &project.join("s1.jsonl")),
            claude_hook("s2", None, &remote),
            claude_hook("s2", Some("a2"), &remote),
            HookIdentity::Codex { rollout }.bind().unwrap(),
            agy_hook("c1").bind().unwrap(),
            agy_hook("c2").bind().unwrap(),
        ]
        .map(|session| (session.key.canonical_id(), session.transcript_path));
        let mut listed: Vec<_> = local_transcripts(&config)
            .into_iter()
            .map(|transcript| (transcript.key.canonical_id(), transcript.path))
            .collect();
        bound.sort();
        listed.sort();
        assert_eq!(listed, bound);
    }
}
