use std::env;
use std::fmt::Display;
use std::io;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use ctxctl_app::{CtxApp, claude_hook_session};
use ctxctl_domain::SessionKey;
use ctxctl_render::{meter_line, post_compaction_message};
use ctxctl_transcript::codex_thread_id;
use serde_json::{Value, json};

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

/// Answers a hook. It returns nothing, because a hook must not fail the harness: what goes wrong is
/// reported on stderr and the harness gets an empty answer.
pub fn run_hook(app: Result<CtxApp, String>, target: HookHarness) {
    let input = succeeded("read the hook's input", serde_json::from_reader(io::stdin().lock()));
    let app = app.inspect_err(|err| eprintln!("ctxctl: {err}")).ok();
    let output = match (app, input) {
        (Some(app), Some(input)) => match target {
            HookHarness::Claude { event } => handle_claude(&app, event, &input),
            HookHarness::Codex { event } => handle_codex(&app, event, &input),
            HookHarness::Agy { event } => handle_agy(&app, event, &input),
        },
        (None, _) | (_, None) => json!({}),
    };
    println!("{output}");
}

fn handle_claude(app: &CtxApp, event: ClaudeHookEvent, input: &Value) -> Value {
    let Some((session_id, main_transcript)) =
        required(input, "session_id", Value::as_str).zip(required(input, "transcript_path", Value::as_str))
    else {
        return json!({});
    };
    let agent_id = input.get("agent_id").and_then(Value::as_str);
    let (key, transcript) = claude_hook_session(session_id, agent_id, Path::new(main_transcript));
    let cwd = input.get("cwd").and_then(Value::as_str).map(Path::new);

    match event {
        ClaudeHookEvent::PreToolUse => {
            if let Some(tool_use_id) = required(input, "tool_use_id", Value::as_str) {
                succeeded(
                    "bind the tool call",
                    app.bind_claude_tool_call(tool_use_id, &key, &transcript),
                );
            }
            json!({})
        }
        ClaudeHookEvent::PostToolBatch => emit_claude_meter(app, "PostToolBatch", &key, &transcript),
        ClaudeHookEvent::UserPromptSubmit => emit_claude_meter(app, "UserPromptSubmit", &key, &transcript),
        ClaudeHookEvent::PreCompact => {
            succeeded("index the session", app.ingest(&key, &transcript));
            if let Some(dir) = cwd {
                succeeded("capture the workspace", app.capture_workspace_snapshot(&key, dir));
            }
            json!({})
        }
        ClaudeHookEvent::SessionStart => {
            if let Some(dir) = cwd {
                succeeded("capture the workspace", app.capture_workspace_snapshot(&key, dir));
            }
            let source = input.get("source").and_then(Value::as_str).unwrap_or("");
            if (source == "compact" || source == "clear")
                && let Some(context) = succeeded(
                    "list the session's files",
                    app.post_compact_context(&key, &transcript, cwd),
                )
            {
                return json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": post_compaction_message(&context, app.config().limits)
                    }
                });
            }
            json!({})
        }
    }
}

fn emit_claude_meter(app: &CtxApp, event_name: &str, key: &SessionKey, transcript_path: &Path) -> Value {
    if let Some(Some(meter)) = succeeded("read the meter", app.meter_for_new_turn(key, transcript_path)) {
        return json!({
            "hookSpecificOutput": {
                "hookEventName": event_name,
                "additionalContext": meter_line(&meter)
            }
        });
    }
    json!({})
}

fn handle_codex(app: &CtxApp, event: CodexHookEvent, input: &Value) -> Value {
    let transcript_path = input.get("transcript_path").and_then(Value::as_str).map(PathBuf::from);
    let thread_id = transcript_path
        .as_deref()
        .and_then(codex_thread_id)
        .or_else(|| input.get("thread_id").and_then(Value::as_str).map(str::to_string))
        .or_else(|| required(input, "session_id", Value::as_str).map(str::to_string));
    let cwd = input.get("cwd").and_then(Value::as_str).map(PathBuf::from);

    let Some(tid) = thread_id else {
        return json!({});
    };
    let key = SessionKey::Codex { thread_id: tid };

    match event {
        CodexHookEvent::UserPromptSubmit => {
            if let Some(tpath) = transcript_path.as_deref()
                && let Some(Some(meter)) = succeeded("read the meter", app.meter_for_new_turn(&key, tpath))
            {
                return json!({
                    "hookSpecificOutput": {
                        "hookEventName": "UserPromptSubmit",
                        "additionalContext": meter_line(&meter)
                    }
                });
            }
            json!({})
        }
        CodexHookEvent::SessionStart => {
            if let Some(dir) = cwd.as_deref() {
                succeeded("capture the workspace", app.capture_workspace_snapshot(&key, dir));
            }
            let source = input.get("source").and_then(Value::as_str).unwrap_or("");
            if source == "compact"
                && let Some(tpath) = transcript_path.as_deref()
                && let Some(context) = succeeded(
                    "list the session's files",
                    app.post_compact_context(&key, tpath, cwd.as_deref()),
                )
            {
                return json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": post_compaction_message(&context, app.config().limits)
                    }
                });
            }
            json!({})
        }
    }
}

fn handle_agy(app: &CtxApp, event: AgyHookEvent, input: &Value) -> Value {
    match event {
        AgyHookEvent::PreInvocation => {
            #[expect(clippy::disallowed_methods, reason = "`AppConfig` has no setting for this variable")]
            let turned_off = env::var("CTXCTL_AGY_METER").as_deref() == Ok("0");
            if turned_off {
                return json!({});
            }
            if required(input, "invocationNum", Value::as_u64) != Some(0) {
                return json!({});
            }
            let Some(conv_id) = required(input, "conversationId", Value::as_str) else {
                return json!({});
            };
            #[expect(
                clippy::disallowed_methods,
                reason = "`ctxctl-app` has no use case that finds a hook's transcript"
            )]
            let full_from_artifacts = input
                .get("artifactDirectoryPath")
                .and_then(Value::as_str)
                .map(|dir| PathBuf::from(dir).join(".system_generated/logs/transcript_full.jsonl"))
                .filter(|p| p.exists());
            let Some(tpath) =
                full_from_artifacts.or_else(|| required(input, "transcriptPath", Value::as_str).map(PathBuf::from))
            else {
                return json!({});
            };
            let key = SessionKey::Agy {
                conversation_id: conv_id.to_string(),
            };
            if let Some(Some(meter)) = succeeded("read the meter", app.meter_for_new_turn(&key, &tpath)) {
                return json!({
                    "injectSteps": [{
                        "systemMessage": { "systemMessage": meter_line(&meter) }
                    }],
                    "terminationBehavior": ""
                });
            }
            json!({})
        }
    }
}

/// A field that the harness always sends with this event.
fn required<'a, T>(input: &'a Value, field: &str, read: impl FnOnce(&'a Value) -> Option<T>) -> Option<T> {
    let value = input.get(field).and_then(read);
    if value.is_none() {
        eprintln!("ctxctl: the hook's input has no usable `{field}`");
    }
    value
}

/// A hook must not fail the harness, so an error goes to stderr and the harness carries on without the result.
fn succeeded<T>(action: &str, result: Result<T, impl Display>) -> Option<T> {
    result
        .inspect_err(|err| eprintln!("ctxctl: could not {action}: {err}"))
        .ok()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests write the transcripts that the hooks read"
)]
mod tests {
    use super::*;
    use ctxctl_app::AppConfig;
    use ctxctl_domain::{Clock, PolicyLimits, ReadCutoff, SearchMode, SearchQuery};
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
        let cfg = AppConfig {
            state_dir: tmp.path().join("state"),
            claude_config_dir: tmp.path().join("claude"),
            codex_home: tmp.path().join("codex"),
            agy_data_dir: tmp.path().join("agy"),
            context_limits: Default::default(),
            limits: PolicyLimits::default(),
        };
        CtxApp::open(cfg, Arc::new(FixedClock(1_700_000_000))).unwrap()
    }

    #[test]
    fn a_claude_tool_call_binds_to_the_agent_that_made_it() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);
        let main = tmp.path().join("s1.jsonl");
        let sub = tmp.path().join("s1/subagents/agent-2.jsonl");
        for (tool_use_id, agent_id, bound_agent, transcript) in [
            ("toolu_main", None, None, &main),
            ("toolu_blank", Some(""), None, &main),
            ("toolu_sub", Some("2"), Some("2"), &sub),
        ] {
            handle_claude(
                &app,
                ClaudeHookEvent::PreToolUse,
                &json!({
                    "session_id": "s1",
                    "agent_id": agent_id,
                    "tool_use_id": tool_use_id,
                    "transcript_path": main
                }),
            );
            let bound = app
                .resolve_mcp_call(Some(&json!({"claudecode/toolUseId": tool_use_id})))
                .unwrap();
            let key = SessionKey::Claude {
                session_id: "s1".into(),
                agent_id: bound_agent.map(str::to_string),
            };
            assert_eq!(bound, (key, transcript.clone()));
        }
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
            handle_claude(&app, event, &input).to_string()
        };
        let search = || {
            hook(ClaudeHookEvent::PreToolUse);
            let (key, transcript) = app.resolve_mcp_call(Some(&json!({"claudecode/toolUseId": "toolu_1"})))?;
            let query = SearchQuery {
                query: "the port is".into(),
                mode: SearchMode::Literal,
                provenance: None,
                limit: 10,
                cutoff: ReadCutoff::Live,
            };
            app.search(&key, &transcript, &query)
        };

        // Claude Code can run a subagent's first hooks before it has written the subagent's transcript.
        fs::write(&main, claude_transcript("the port is 48213", 900_000)).unwrap();
        assert_eq!(hook(ClaudeHookEvent::PostToolBatch), "{}");
        assert!(search().is_err());

        fs::create_dir_all(sub.parent().unwrap()).unwrap();
        fs::write(&sub, claude_transcript("the port is 5150", 7_000)).unwrap();
        let meter = hook(ClaudeHookEvent::PostToolBatch);
        assert!(meter.contains("[ctx] turn 1 (last) | 7.0k/"), "{meter}");
        let found: Vec<String> = search().unwrap().into_iter().map(|hit| hit.snippet).collect();
        assert_eq!(found, ["the port is 5150"]);
    }

    #[test]
    fn only_a_session_that_lost_its_context_gets_its_files_back() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);
        let transcript = tmp.path().join("session.jsonl");
        fs::write(&transcript, include_str!("../../../tests/fixtures/claude_sample.jsonl")).unwrap();
        let input = |source| json!({"session_id": "s1", "source": source, "transcript_path": transcript});

        for (source, lost_context) in [
            ("startup", false),
            ("resume", false),
            ("compact", true),
            ("clear", true),
        ] {
            let answer = handle_claude(&app, ClaudeHookEvent::SessionStart, &input(source));
            assert_eq!(
                answer.to_string().contains("src/auth/token.rs"),
                lost_context,
                "{source}"
            );
        }
        for (source, lost_context) in [("startup", false), ("resume", false), ("compact", true)] {
            let answer = handle_codex(&app, CodexHookEvent::SessionStart, &input(source));
            assert_eq!(answer != json!({}), lost_context, "{source}");
        }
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
        let answer = handle_claude(&app, ClaudeHookEvent::SessionStart, &input);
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
            include_str!("../../../tests/fixtures/agy_sample.jsonl"),
        )
        .unwrap();

        // Mid-turn invocation (invocationNum > 0) stays silent.
        let mid = handle_agy(
            &app,
            AgyHookEvent::PreInvocation,
            &json!({
                "conversationId": "conv-meter",
                "invocationNum": 1,
                "artifactDirectoryPath": artifacts
            }),
        );
        assert_eq!(mid, json!({}));

        // Turn boundary (invocationNum == 0) emits strict PreInvocationHookResult.
        let first = handle_agy(
            &app,
            AgyHookEvent::PreInvocation,
            &json!({
                "conversationId": "conv-meter",
                "invocationNum": 0,
                "artifactDirectoryPath": artifacts
            }),
        );
        let msg = first["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("expected injected meter line");
        assert!(msg.starts_with("[ctx] "));
        assert_eq!(first["terminationBehavior"], "");

        // Re-running on the same turn is deduplicated.
        let dup = handle_agy(
            &app,
            AgyHookEvent::PreInvocation,
            &json!({
                "conversationId": "conv-meter",
                "invocationNum": 0,
                "artifactDirectoryPath": artifacts
            }),
        );
        assert_eq!(dup, json!({}));
    }
}
