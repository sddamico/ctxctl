use std::error::Error;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use ctxctl_app::{BoundSession, CtxApp, HookIdentity, StepError};
use ctxctl_domain::{ReportedWindow, SessionSource};
use ctxctl_render::{meter_line, post_compaction_message};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::with_causes;

#[derive(Subcommand)]
pub enum HookHarness {
    /// Claude Code lifecycle hooks.
    Claude {
        #[command(subcommand)]
        event: ClaudeHookEvent,
    },
    /// Codex lifecycle hooks.
    Codex {
        #[command(subcommand)]
        event: CodexHookEvent,
    },
    /// Antigravity (agy) lifecycle hooks.
    Agy {
        #[command(subcommand)]
        event: AgyHookEvent,
    },
}

#[derive(Subcommand)]
pub enum ClaudeHookEvent {
    PreToolUse,
    PostToolBatch,
    UserPromptSubmit,
    PreCompact,
    SessionStart,
}

#[derive(Subcommand)]
pub enum CodexHookEvent {
    UserPromptSubmit,
    SessionStart,
}

#[derive(Subcommand)]
pub enum AgyHookEvent {
    PreInvocation,
}

/// A subagent's hooks give its `agent_id`, but the main session's transcript.
#[derive(Deserialize)]
struct ClaudeSession {
    session_id: String,
    agent_id: Option<String>,
    transcript_path: PathBuf,
    /// Only `PreToolUse` and `PostToolBatch` give the model with its window.
    model: Option<String>,
    context_window: Option<ClaudeWindow>,
}

#[derive(Deserialize)]
struct ClaudeWindow {
    context_window_size: Option<u64>,
}

#[derive(Deserialize)]
struct ClaudeToolCall {
    #[serde(flatten)]
    session: ClaudeSession,
    tool_use_id: String,
}

#[derive(Deserialize)]
struct ClaudeCompaction {
    #[serde(flatten)]
    session: ClaudeSession,
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ClaudeStart {
    #[serde(flatten)]
    session: ClaudeSession,
    source: SessionSource,
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
struct CodexSession {
    /// `null` in a session that Codex doesn't save. Naming the function makes serde refuse input without the field.
    #[serde(deserialize_with = "Option::deserialize")]
    transcript_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct CodexStart {
    #[serde(flatten)]
    session: CodexSession,
    source: SessionSource,
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgyInvocation {
    conversation_id: String,
    /// Counts the model's replies to one prompt, from 0.
    invocation_num: u64,
    artifact_directory_path: PathBuf,
}

impl ClaudeSession {
    fn bind(self) -> Option<BoundSession> {
        bound(HookIdentity::Claude {
            session_id: self.session_id,
            agent_id: self.agent_id,
            main_transcript: self.transcript_path,
            window: self
                .model
                .zip(self.context_window.and_then(|window| window.context_window_size))
                .map(|(model, tokens)| ReportedWindow { model, tokens }),
        })
    }
}

impl CodexSession {
    fn bind(self) -> Option<BoundSession> {
        bound(HookIdentity::Codex {
            rollout: self.transcript_path?,
        })
    }
}

/// Answers a hook. It returns nothing, because a hook must not fail the harness: what goes wrong is
/// reported on stderr and the harness gets an empty answer.
pub fn run_hook(app: Result<CtxApp, String>, target: HookHarness) {
    // Claude Code puts what this hook prints into the prompt for the summary.
    let is_silent = matches!(
        target,
        HookHarness::Claude {
            event: ClaudeHookEvent::PreCompact
        }
    );
    let mut input = Vec::new();
    let read = succeeded("read the hook's input", io::stdin().lock().read_to_end(&mut input));
    let app = app.inspect_err(|err| eprintln!("ctxctl: {err}")).ok();
    let answer = app.zip(read).and_then(|(app, _)| match target {
        HookHarness::Claude { event } => handle_claude(&app, event, &input),
        HookHarness::Codex { event } => handle_codex(&app, event, &input),
        HookHarness::Agy { event } => handle_agy(&app, event, &input),
    });
    if !is_silent {
        println!("{}", answer.unwrap_or_else(|| json!({})));
    }
}

fn handle_claude(app: &CtxApp, event: ClaudeHookEvent, input: &[u8]) -> Option<Value> {
    match event {
        ClaudeHookEvent::PreToolUse => {
            let call: ClaudeToolCall = parsed(input)?;
            let session = call.session.bind()?;
            succeeded(
                "bind the tool call",
                app.bind_claude_tool_call(&call.tool_use_id, session),
            );
            None
        }
        ClaudeHookEvent::PostToolBatch => {
            let session = parsed::<ClaudeSession>(input)?.bind()?;
            Some(additional_context("PostToolBatch", &new_meter_line(app, session)?))
        }
        ClaudeHookEvent::UserPromptSubmit => {
            let session = parsed::<ClaudeSession>(input)?.bind()?;
            Some(additional_context("UserPromptSubmit", &new_meter_line(app, session)?))
        }
        ClaudeHookEvent::PreCompact => {
            let compaction: ClaudeCompaction = parsed(input)?;
            let session = compaction.session.bind()?;
            report(app.before_compaction(session, compaction.cwd.as_deref()));
            None
        }
        ClaudeHookEvent::SessionStart => {
            let start: ClaudeStart = parsed(input)?;
            start_session(app, start.session.bind()?, start.source, start.cwd.as_deref())
        }
    }
}

fn handle_codex(app: &CtxApp, event: CodexHookEvent, input: &[u8]) -> Option<Value> {
    match event {
        CodexHookEvent::UserPromptSubmit => {
            let session = parsed::<CodexSession>(input)?.bind()?;
            Some(additional_context("UserPromptSubmit", &new_meter_line(app, session)?))
        }
        CodexHookEvent::SessionStart => {
            let start: CodexStart = parsed(input)?;
            start_session(app, start.session.bind()?, start.source, start.cwd.as_deref())
        }
    }
}

fn handle_agy(app: &CtxApp, event: AgyHookEvent, input: &[u8]) -> Option<Value> {
    match event {
        AgyHookEvent::PreInvocation => {
            let invocation: AgyInvocation = parsed(input)?;
            if invocation.invocation_num != 0 {
                return None;
            }
            let session = bound(HookIdentity::Agy {
                conversation_id: invocation.conversation_id,
                artifacts_dir: invocation.artifact_directory_path,
            })?;
            Some(json!({
                "injectSteps": [{
                    "systemMessage": { "systemMessage": new_meter_line(app, session)? }
                }],
                "terminationBehavior": ""
            }))
        }
    }
}

fn new_meter_line(app: &CtxApp, session: BoundSession) -> Option<String> {
    let meter = succeeded("read the meter", app.turn_started(session))??;
    Some(meter_line(&meter))
}

fn start_session(app: &CtxApp, session: BoundSession, source: SessionSource, cwd: Option<&Path>) -> Option<Value> {
    let started = app.session_started(session, source, cwd);
    report(started.failures);
    let message = post_compaction_message(&started.lost_context?, app.config().limits);
    Some(additional_context("SessionStart", &message))
}

/// How Claude Code and Codex take text for the model.
fn additional_context(event: &str, text: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": event,
            "additionalContext": text
        }
    })
}

fn parsed<T: DeserializeOwned>(input: &[u8]) -> Option<T> {
    succeeded("read the hook's input", serde_json::from_slice(input))
}

fn bound(identity: HookIdentity) -> Option<BoundSession> {
    succeeded("tell which session this is", identity.bind())
}

/// A hook must not fail the harness, so an error goes to stderr and the harness carries on without the result.
fn succeeded<T>(action: &str, result: Result<T, impl Error + 'static>) -> Option<T> {
    result
        .inspect_err(|err| eprintln!("ctxctl: could not {action}: {}", with_causes(err)))
        .ok()
}

fn report(failures: Vec<StepError>) {
    for failure in failures {
        eprintln!("ctxctl: {}", with_causes(&failure));
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests write the transcripts that the hooks read"
)]
mod tests {
    use super::*;
    use ctxctl_app::{AppConfig, CallIdentity, SearchRequest};
    use ctxctl_domain::{Clock, SearchMode};
    use std::fs;
    use std::sync::Arc;
    use tempfile::TempDir;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            self.0
        }
    }

    fn open_app(tmp: &TempDir) -> CtxApp {
        CtxApp::open(AppConfig::rooted_at(tmp.path()), Arc::new(FixedClock(1_700_000_000))).unwrap()
    }

    /// A prompt and a reply that reports `input_tokens`, as Claude Code records them.
    fn claude_transcript(prompt: &str, input_tokens: u64) -> String {
        [
            json!({"type": "user", "message": {"role": "user", "content": prompt}}),
            json!({"type": "assistant", "message": {
                "id": "msg_1", "role": "assistant", "model": "claude-opus-5-6",
                "content": [{"type": "text", "text": "noted"}],
                "usage": {"input_tokens": input_tokens, "output_tokens": 5}
            }}),
        ]
        .map(|row| format!("{row}\n"))
        .concat()
    }

    #[test]
    fn a_claude_subagent_sees_its_own_session_and_never_its_parents() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);
        let main = tmp.path().join("s1.jsonl");
        let sub = tmp.path().join("s1/subagents/agent-2.jsonl");
        let hook = |event| {
            let input = json!({
                "session_id": "s1", "agent_id": "2", "tool_use_id": "toolu_1", "transcript_path": main
            });
            handle_claude(&app, event, input.to_string().as_bytes()).map(|answer| answer.to_string())
        };
        let search = || {
            hook(ClaudeHookEvent::PreToolUse);
            let session = app.bind_call(CallIdentity::ClaudeToolUse {
                tool_use_id: "toolu_1".into(),
            })?;
            let request = SearchRequest {
                query: "the port is".into(),
                mode: SearchMode::Literal,
                provenance: None,
                limit: None,
            };
            app.search(session, request)
        };

        // Claude Code can run a subagent's first hooks before it has written the subagent's transcript.
        fs::write(&main, claude_transcript("the port is 48213", 900_000)).unwrap();
        assert_eq!(hook(ClaudeHookEvent::PostToolBatch), None);
        assert!(search().is_err());

        fs::create_dir_all(sub.parent().unwrap()).unwrap();
        fs::write(&sub, claude_transcript("the port is 5150", 7_000)).unwrap();
        let meter = hook(ClaudeHookEvent::PostToolBatch).unwrap();
        assert!(meter.contains("[ctx] turn 1 (last) | 7.0k/"), "{meter}");
        let found: Vec<String> = search()
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.snippet.into_inner())
            .collect();
        assert_eq!(found, ["the port is 5150"]);
    }

    #[test]
    fn a_long_session_s_files_fit_in_what_a_hook_may_print() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);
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
        let input = json!({"session_id": "s1", "source": "compact", "transcript_path": transcript, "cwd": tmp.path()});
        let answer = handle_claude(&app, ClaudeHookEvent::SessionStart, input.to_string().as_bytes()).unwrap();
        let message = answer["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(
            message.contains("Edit_399.rs") && message.contains("Read_399.rs"),
            "{message}"
        );
        // Past this, Claude Code and Codex show the agent only a preview.
        assert!(message.len() < 10_000, "{}", message.len());
    }

    #[test]
    fn agy_pre_invocation_emits_meter_by_default_on_turn_boundary_only() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);

        let artifacts = tmp.path().join("agy/brain/conv-meter");
        let logs = artifacts.join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript_full.jsonl"),
            include_str!("../../../tests/fixtures/transcripts/agy_sample.jsonl"),
        )
        .unwrap();

        let answer = |invocation: u64| {
            let input = json!({
                "conversationId": "conv-meter", "invocationNum": invocation, "artifactDirectoryPath": artifacts
            });
            handle_agy(&app, AgyHookEvent::PreInvocation, input.to_string().as_bytes())
        };
        assert_eq!(answer(1), None, "in the middle of a turn");

        let first = answer(0).unwrap();
        let message = first["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(message.starts_with("[ctx] "), "{message}");
        assert_eq!(first["terminationBehavior"], "");

        assert_eq!(answer(0), None, "the same turn again");
    }
}
