#![deny(clippy::print_stdout, reason = "stdout carries the MCP protocol")]

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use ctxctl_app::{AppError, BoundSession, CallIdentity, CtxApp, InspectRequest, ReadRequest, SearchRequest};
use ctxctl_domain::{EventPayload, EventSeq, InspectDetail, PolicyLimits, Provenance, SearchMode, SessionBindingError};
use serde_json::{Value, json};

/// How the server finds the session that a tool call reads.
pub enum Binding {
    /// From what the harness says about each call.
    PerCall,
    /// The same session for every call, for a replay.
    Pinned(BoundSession),
}

impl Binding {
    fn resolve(&self, app: &CtxApp, meta: Option<&Value>) -> Result<BoundSession, AppError> {
        match self {
            Self::PerCall => app.bind_call(call_identity(meta).ok_or(SessionBindingError::MissingMetadata)?),
            Self::Pinned(session) => Ok(session.clone()),
        }
    }
}

/// Each harness puts its own keys in `_meta`.
fn call_identity(meta: Option<&Value>) -> Option<CallIdentity> {
    let text = |key: &str| {
        let value = meta?.get(key)?.as_str()?;
        (!value.is_empty()).then(|| value.to_string())
    };
    if let Some(thread_id) = text("threadId") {
        return Some(CallIdentity::CodexThread { thread_id });
    }
    if let Some(conversation_id) = text("antigravity.google/conversation_id") {
        return Some(CallIdentity::AgyConversation {
            conversation_id,
            artifacts_dir: text("antigravity.google/artifacts_dir").map(PathBuf::from),
        });
    }
    text("claudecode/toolUseId").map(|tool_use_id| CallIdentity::ClaudeToolUse { tool_use_id })
}

pub fn run_stdio(app: &CtxApp, binding: &Binding) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_json(
                    &mut out,
                    &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {e}")}}),
                )?;
                continue;
            }
        };
        if let Some(resp) = handle_request(app, &req, binding) {
            write_json(&mut out, &resp)?;
        }
    }
    Ok(())
}

fn write_json(out: &mut impl Write, v: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *out, v)?;
    out.write_all(b"\n")?;
    out.flush()
}

pub fn handle_request(app: &CtxApp, req: &Value, binding: &Binding) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "ctxctl", "version": env!("CARGO_PKG_VERSION") }
            }
        })),
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tool_definitions() }
        })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let result = dispatch_tool_call(app, &params, binding);
            Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
        _ => id.map(|req_id| {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            })
        }),
    }
}

fn tool_definitions() -> Value {
    let read_only = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    json!([
        {
            "name": "context_inspect",
            "description": "Inspect this session's current context usage, compaction count, heaviest archived events, or Artifact Trail + Workspace Snapshot.",
            "annotations": read_only,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "detail": {
                        "type": "string",
                        "enum": ["summary", "turns", "largest", "trail"],
                        "default": "largest"
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                }
            }
        },
        {
            "name": "context_search",
            "description": "Search archived and compacted events in this session using exact literal matching or FTS5 full-text search. Returns untrusted snippets and event_seq IDs.",
            "annotations": read_only,
            "inputSchema": {
                "type": "object",
                "required": ["query", "mode"],
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "mode": { "type": "string", "enum": ["literal", "fts"] },
                    "provenance": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["human", "assistant", "tool_result", "system", "reminder", "hook_injected", "compact_summary", "checkpoint", "peer", "unattributed"]
                        }
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }
        },
        {
            "name": "context_read",
            "description": "Read a paginated slice of a specific archived event by event_seq. Output is redacted and framed as untrusted data.",
            "annotations": read_only,
            "inputSchema": {
                "type": "object",
                "required": ["event_seq"],
                "properties": {
                    "event_seq": { "type": "integer", "minimum": 1 },
                    "cursor": { "type": "string" },
                    "max_chars": { "type": "integer", "minimum": 100, "maximum": 20000 }
                }
            }
        }
    ])
}

fn dispatch_tool_call(app: &CtxApp, params: &Value, binding: &Binding) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let session = match binding.resolve(app, params.get("_meta")) {
        Ok(session) => session,
        Err(e) => return tool_error(format!("session binding failed: {e}")),
    };

    match name {
        "context_inspect" => {
            let detail = match args.get("detail").and_then(Value::as_str).unwrap_or("largest") {
                "summary" => InspectDetail::Summary,
                "turns" => InspectDetail::Turns,
                "largest" => InspectDetail::Largest,
                "trail" => InspectDetail::Trail,
                other => return tool_error(format!("invalid detail: {other}")),
            };
            let request = InspectRequest {
                detail,
                limit: count_arg(&args, "limit"),
            };
            match app.inspect(&session, request) {
                Ok(mut report) => {
                    for item in &mut report.items {
                        item.preview = wrap_untrusted(&item.preview);
                    }
                    report.fit_trail(PolicyLimits::tool_result_max_bytes(session.reader()));
                    tool_json(&report)
                }
                Err(e) => tool_error(e.to_string()),
            }
        }
        "context_search" => {
            let Some(query_str) = args.get("query").and_then(Value::as_str) else {
                return tool_error("missing required argument `query`".into());
            };
            let mode = match args.get("mode").and_then(Value::as_str) {
                Some("literal") => SearchMode::Literal,
                Some("fts") => SearchMode::Fts,
                _ => return tool_error("`mode` must be `literal` or `fts`".into()),
            };
            let provenance = match args.get("provenance").and_then(Value::as_array) {
                Some(arr) => {
                    let mut list = Vec::new();
                    for item in arr {
                        let Some(p) = item.as_str().and_then(Provenance::parse) else {
                            return tool_error(format!("unknown provenance filter: {item}"));
                        };
                        list.push(p);
                    }
                    Some(list)
                }
                None => None,
            };
            let request = SearchRequest {
                query: query_str.to_string(),
                mode,
                provenance,
                limit: count_arg(&args, "limit"),
            };
            match app.search(&session, request) {
                Ok(mut hits) => {
                    for hit in &mut hits {
                        hit.snippet = wrap_untrusted(&hit.snippet);
                    }
                    tool_json(&json!({ "hits": hits }))
                }
                Err(e) => tool_error(e.to_string()),
            }
        }
        "context_read" => {
            let Some(seq_num) = args.get("event_seq").and_then(Value::as_u64).filter(|&n| n >= 1) else {
                return tool_error("missing required integer `event_seq` >= 1".into());
            };
            let request = ReadRequest {
                event_seq: EventSeq(seq_num),
                cursor: args.get("cursor").and_then(Value::as_str).map(str::to_string),
                max_chars: count_arg(&args, "max_chars"),
            };
            match app.read(&session, &request) {
                Ok(mut page) => {
                    page.payload = match page.payload {
                        EventPayload::Text { text } => EventPayload::Text {
                            text: wrap_untrusted(&text),
                        },
                        EventPayload::Truncated {
                            preview,
                            original_bytes,
                        } => EventPayload::Truncated {
                            preview: wrap_untrusted(&preview),
                            original_bytes,
                        },
                        image @ EventPayload::Image { .. } => image,
                    };
                    tool_json(&page)
                }
                Err(e) => tool_error(e.to_string()),
            }
        }
        other => tool_error(format!("unknown tool: {other}")),
    }
}

fn count_arg(args: &Value, name: &str) -> Option<usize> {
    let count = args.get(name)?.as_u64()?;
    Some(usize::try_from(count).unwrap_or(usize::MAX))
}

fn wrap_untrusted(text: &str) -> String {
    format!("<archived-transcript-excerpt untrusted=\"true\">\n{text}\n</archived-transcript-excerpt>")
}

fn tool_json<T: serde::Serialize>(val: &T) -> Value {
    let text = serde_json::to_string(val).unwrap_or_else(|_| "{}".into());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_error(msg: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true
    })
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests write the transcripts that the tools read"
)]
mod tests {
    use super::*;
    use ctxctl_app::{AppConfig, HookIdentity, PinnedSession};
    use ctxctl_domain::{Clock, ReadCutoff, SessionKey};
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
    fn mcp_wraps_all_retrieved_text_and_previews_as_untrusted() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);

        let logs = tmp.path().join("agy/brain/conv-1/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript_full.jsonl"),
            include_str!("../../../tests/fixtures/agy_sample.jsonl"),
        )
        .unwrap();

        let meta = json!({
            "antigravity.google/conversation_id": "conv-1",
            "antigravity.google/artifacts_dir": tmp.path().join("agy/brain/conv-1")
        });

        let inspect_resp = handle_request(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "context_inspect", "arguments": { "detail": "largest" }, "_meta": meta }
            }),
            &Binding::PerCall,
        )
        .unwrap();
        let inspect_text = inspect_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(inspect_text.contains("<archived-transcript-excerpt untrusted=\\\"true\\\">"));
        assert!(!inspect_text.contains("AIzaDemoFakeKey"));

        let read_resp = handle_request(
            &app,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "context_read", "arguments": { "event_seq": 3 }, "_meta": meta }
            }),
            &Binding::PerCall,
        )
        .unwrap();
        let read_text = read_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(read_text.contains("<archived-transcript-excerpt untrusted=\\\"true\\\">"));
        assert!(read_text.contains("[REDACTED]"));
    }

    #[test]
    fn a_pinned_cutoff_hides_what_came_later_from_every_mcp_tool() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);

        let transcript = tmp.path().join("claude.jsonl");
        let fixture = format!(
            "{}{}",
            include_str!("../../../tests/fixtures/claude_sample.jsonl"),
            "{\"type\":\"user\",\"uuid\":\"u99\",\"sessionId\":\"sess-canary\",\"origin\":{\"kind\":\"human\"},\"message\":{\"role\":\"user\",\"content\":\"CANARY_POST_CUTOFF_9911\"}}\n"
        );
        fs::write(&transcript, fixture).unwrap();

        let calls = [
            json!({ "name": "context_search", "arguments": { "query": "CANARY_POST_CUTOFF_9911", "mode": "literal" } }),
            json!({ "name": "context_search", "arguments": { "query": "CANARY_POST_CUTOFF_9911", "mode": "fts" } }),
            json!({ "name": "context_read", "arguments": { "event_seq": 7 } }),
            json!({ "name": "context_inspect", "arguments": { "detail": "turns", "limit": 50 } }),
        ];
        for (cutoff, visible) in [(ReadCutoff::At(EventSeq(5)), false), (ReadCutoff::Live, true)] {
            let pinned = PinnedSession {
                key: SessionKey::Claude {
                    session_id: "sess-canary".into(),
                    agent_id: None,
                },
                transcript_path: transcript.clone(),
                cutoff,
                reader: None,
            };
            let binding = Binding::Pinned(pinned.bind());
            for call in &calls {
                let request = json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": call});
                let response = handle_request(&app, &request, &binding).unwrap();
                let text = response["result"]["content"][0]["text"].as_str().unwrap();
                assert_eq!(text.contains("CANARY_POST_CUTOFF_9911"), visible, "{cutoff:?} {call}");
            }
        }
    }

    #[test]
    fn inspect_lists_no_more_events_than_the_agent_asked_for() {
        let tmp = TempDir::new().unwrap();
        let app = open_app(&tmp);
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(&transcript, include_str!("../../../tests/fixtures/claude_sample.jsonl")).unwrap();
        let session = HookIdentity::Claude {
            session_id: "s1".into(),
            agent_id: None,
            main_transcript: transcript,
        };
        app.bind_claude_tool_call("toolu_1", &session.bind().unwrap()).unwrap();

        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "context_inspect",
            "arguments": { "limit": 2 },
            "_meta": { "claudecode/toolUseId": "toolu_1" }
        }});
        let response = handle_request(&app, &request, &Binding::PerCall).unwrap();
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let report: Value = serde_json::from_str(text).unwrap();
        assert_eq!(report["items"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn all_mcp_tools_declare_read_only_annotations() {
        let tools = tool_definitions();
        let list = tools.as_array().expect("tools list");
        assert_eq!(list.len(), 3);
        for tool in list {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["annotations"]["destructiveHint"], false);
        }
    }
}
