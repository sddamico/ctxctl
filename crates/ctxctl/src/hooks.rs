use std::env;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use ctxctl_app::CtxApp;
use ctxctl_domain::SessionKey;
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
                let _ = app.bind_claude_tool_call(tool_use_id, sid.to_string(), agent_id, tpath);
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
                let _ = app.ingest(&key, tpath);
                if let Some(dir) = cwd.as_deref() {
                    let _ = app.capture_workspace_snapshot(&key, dir);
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
                let _ = app.capture_workspace_snapshot(&key, dir);
            }
            let source = input.get("source").and_then(Value::as_str).unwrap_or("");
            if (source == "compact" || source == "clear")
                && let Some(tpath) = transcript_path.as_deref()
                && let Ok(text) = app.format_post_compact_context(&key, tpath, cwd.as_deref())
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
    if let Ok(Some(line)) = app.emit_meter_if_new_turn(&key, tpath) {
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
        .and_then(extract_codex_thread_id_from_path)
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
                && let Ok(Some(line)) = app.emit_meter_if_new_turn(&key, tpath)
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
                let _ = app.capture_workspace_snapshot(&key, dir);
            }
            let source = input.get("source").and_then(Value::as_str).unwrap_or("");
            if source == "compact"
                && let Some(tpath) = transcript_path.as_deref()
                && let Ok(text) = app.format_post_compact_context(&key, tpath, cwd.as_deref())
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
            // Opt-in only on agy (injected systemMessages persist in trajectory history).
            if env::var("CTXCTL_AGY_METER").as_deref() != Ok("1") {
                return json!({});
            }
            let invocation_num = input.get("invocationNum").and_then(Value::as_u64).unwrap_or(1);
            if invocation_num != 0 {
                return json!({});
            }
            let Some(conv_id) = input.get("conversationId").and_then(Value::as_str) else {
                return json!({});
            };
            let Some(tpath) = input.get("transcriptPath").and_then(Value::as_str).map(PathBuf::from) else {
                return json!({});
            };
            let key = SessionKey::Agy {
                conversation_id: conv_id.to_string(),
            };
            if let Ok(Some(line)) = app.emit_meter_if_new_turn(&key, &tpath) {
                return json!({
                    "injectSteps": [{
                        "systemMessage": { "systemMessage": line }
                    }]
                });
            }
            json!({})
        }
    }
}

/// Codex rollout filenames end in `<uuid>.jsonl`; prefer the rollout filename over root `session_id`.
fn extract_codex_thread_id_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // Matches `rollout-YYYY-MM-DDTHH-MM-SS-<uuid>` (last 5 hyphen-separated segments = UUID).
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() >= 5 {
        let candidate = parts[parts.len() - 5..].join("-");
        if candidate.len() == 36 && candidate.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Some(candidate);
        }
    }
    None
}
