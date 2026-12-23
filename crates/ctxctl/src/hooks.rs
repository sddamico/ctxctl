use std::env;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use ctxctl_app::{AppError, CtxApp};
use ctxctl_domain::SessionKey;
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

pub fn run_hook(app: &CtxApp, target: HookHarness) -> io::Result<()> {
    let mut raw = String::new();
    io::stdin().read_to_string(&mut raw)?;
    let input: Value = serde_json::from_str(raw.trim()).unwrap_or_else(|_| json!({}));

    let output = match target {
        HookHarness::Claude { event } => handle_claude(app, event, &input),
        HookHarness::Codex { event } => handle_codex(app, event, &input),
        HookHarness::Agy { event } => handle_agy(app, event, &input),
    };
    println!("{output}");
    Ok(())
}

fn handle_claude(app: &CtxApp, event: ClaudeHookEvent, input: &Value) -> Value {
    let session_id = input.get("session_id").and_then(Value::as_str);
    let agent_id = input
        .get("agent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let transcript_path = input.get("transcript_path").and_then(Value::as_str).map(PathBuf::from);
    let cwd = input.get("cwd").and_then(Value::as_str).map(PathBuf::from);

    match event {
        ClaudeHookEvent::PreToolUse => {
            if let (Some(tool_use_id), Some(sid), Some(tpath)) = (
                input.get("tool_use_id").and_then(Value::as_str),
                session_id,
                transcript_path.as_deref(),
            ) {
                succeeded(
                    "bind the tool call",
                    app.bind_claude_tool_call(tool_use_id, sid.to_string(), agent_id, tpath),
                );
            }
            json!({})
        }
        ClaudeHookEvent::PostToolBatch => {
            emit_claude_meter(app, "PostToolBatch", session_id, agent_id, transcript_path.as_deref())
        }
        ClaudeHookEvent::UserPromptSubmit => emit_claude_meter(
            app,
            "UserPromptSubmit",
            session_id,
            agent_id,
            transcript_path.as_deref(),
        ),
        ClaudeHookEvent::PreCompact => {
            if let (Some(sid), Some(tpath)) = (session_id, transcript_path.as_deref()) {
                let key = SessionKey::Claude {
                    session_id: sid.to_string(),
                    agent_id,
                };
                succeeded("index the session", app.ingest(&key, tpath));
                if let Some(dir) = cwd.as_deref() {
                    succeeded("capture the workspace", app.capture_workspace_snapshot(&key, dir));
                }
            }
            json!({})
        }
        ClaudeHookEvent::SessionStart => {
            let Some(sid) = session_id else {
                return json!({});
            };
            let key = SessionKey::Claude {
                session_id: sid.to_string(),
                agent_id,
            };
            if let Some(dir) = cwd.as_deref() {
                succeeded("capture the workspace", app.capture_workspace_snapshot(&key, dir));
            }
            let source = input.get("source").and_then(Value::as_str).unwrap_or("");
            if (source == "compact" || source == "clear")
                && let Some(tpath) = transcript_path.as_deref()
                && let Some(text) = succeeded(
                    "list the session's files",
                    app.format_post_compact_context(&key, tpath, cwd.as_deref()),
                )
            {
                return json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": text
                    }
                });
            }
            json!({})
        }
    }
}

fn emit_claude_meter(
    app: &CtxApp,
    event_name: &str,
    session_id: Option<&str>,
    agent_id: Option<String>,
    transcript_path: Option<&Path>,
) -> Value {
    let (Some(sid), Some(tpath)) = (session_id, transcript_path) else {
        return json!({});
    };
    let key = SessionKey::Claude {
        session_id: sid.to_string(),
        agent_id,
    };
    if let Some(Some(line)) = succeeded("read the meter", app.emit_meter_if_new_turn(&key, tpath)) {
        return json!({
            "hookSpecificOutput": {
                "hookEventName": event_name,
                "additionalContext": line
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
        .or_else(|| input.get("session_id").and_then(Value::as_str).map(str::to_string));
    let cwd = input.get("cwd").and_then(Value::as_str).map(PathBuf::from);

    let Some(tid) = thread_id else {
        return json!({});
    };
    let key = SessionKey::Codex { thread_id: tid };

    match event {
        CodexHookEvent::UserPromptSubmit => {
            if let Some(tpath) = transcript_path.as_deref()
                && let Some(Some(line)) = succeeded("read the meter", app.emit_meter_if_new_turn(&key, tpath))
            {
                return json!({
                    "hookSpecificOutput": {
                        "hookEventName": "UserPromptSubmit",
                        "additionalContext": line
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
                && let Some(text) = succeeded(
                    "list the session's files",
                    app.format_post_compact_context(&key, tpath, cwd.as_deref()),
                )
            {
                return json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": text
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
            if env::var("CTXCTL_AGY_METER").as_deref() == Ok("0") {
                return json!({});
            }
            let invocation_num = input.get("invocationNum").and_then(Value::as_u64).unwrap_or(1);
            if invocation_num != 0 {
                return json!({});
            }
            let Some(conv_id) = input.get("conversationId").and_then(Value::as_str) else {
                return json!({});
            };
            let full_from_artifacts = input
                .get("artifactDirectoryPath")
                .and_then(Value::as_str)
                .map(|dir| PathBuf::from(dir).join(".system_generated/logs/transcript_full.jsonl"))
                .filter(|p| p.exists());
            let Some(tpath) =
                full_from_artifacts.or_else(|| input.get("transcriptPath").and_then(Value::as_str).map(PathBuf::from))
            else {
                return json!({});
            };
            let key = SessionKey::Agy {
                conversation_id: conv_id.to_string(),
            };
            if let Some(Some(line)) = succeeded("read the meter", app.emit_meter_if_new_turn(&key, &tpath)) {
                return json!({
                    "injectSteps": [{
                        "systemMessage": { "systemMessage": line }
                    }],
                    "terminationBehavior": ""
                });
            }
            json!({})
        }
    }
}

/// A hook must not fail the harness, so an error goes to stderr and the harness carries on without the result.
fn succeeded<T>(action: &str, result: Result<T, AppError>) -> Option<T> {
    result
        .inspect_err(|err| eprintln!("ctxctl: could not {action}: {err}"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_app::AppConfig;
    use ctxctl_domain::{Clock, PolicyLimits};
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
        for (tool_use_id, agent_id, expected) in [
            ("toolu_main", None, None),
            ("toolu_blank", Some(""), None),
            ("toolu_sub", Some("agent-2"), Some("agent-2")),
        ] {
            handle_claude(
                &app,
                ClaudeHookEvent::PreToolUse,
                &json!({
                    "session_id": "s1",
                    "agent_id": agent_id,
                    "tool_use_id": tool_use_id,
                    "transcript_path": tmp.path().join("claude.jsonl")
                }),
            );
            let (key, _) = app
                .resolve_mcp_call(Some(&json!({"claudecode/toolUseId": tool_use_id})))
                .unwrap();
            assert_eq!(
                key,
                SessionKey::Claude {
                    session_id: "s1".into(),
                    agent_id: expected.map(str::to_string),
                }
            );
        }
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
