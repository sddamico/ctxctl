#![deny(clippy::print_stdout, reason = "stdout carries the MCP protocol")]

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use ctxctl_app::CtxApp;
use ctxctl_domain::{
    EventPayload, EventSeq, InspectDetail, PolicyLimits, Provenance, ReadCutoff, SearchMode, SearchQuery, SessionKey,
};
use serde_json::{Value, json};

/// Optional locked session + temporal cutoff used exclusively by `ctxctl-eval` Tier 1 replay runs.
#[derive(Clone, Debug)]
pub struct EvalLock {
    pub session_key: SessionKey,
    pub transcript_path: PathBuf,
    pub cutoff: ReadCutoff,
}

pub fn run_stdio(app: &CtxApp, eval_lock: Option<&EvalLock>) -> io::Result<()> {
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
        if let Some(resp) = handle_request(app, &req, eval_lock) {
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

pub fn handle_request(app: &CtxApp, req: &Value, eval_lock: Option<&EvalLock>) -> Option<Value> {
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
            let result = dispatch_tool_call(app, &params, eval_lock);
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

fn dispatch_tool_call(app: &CtxApp, params: &Value, eval_lock: Option<&EvalLock>) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let meta = params.get("_meta");

    let (key, transcript_path, cutoff) = if let Some(lock) = eval_lock {
        (lock.session_key.clone(), lock.transcript_path.clone(), lock.cutoff)
    } else {
        match app.resolve_mcp_call(meta) {
            Ok((k, p)) => (k, p, ReadCutoff::Live),
            Err(e) => return tool_error(format!("session binding failed: {e}")),
        }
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
            let limit = count_arg(&args, "limit");
            match app.inspect(&key, &transcript_path, detail, limit, cutoff) {
                Ok(mut report) => {
                    for item in &mut report.items {
                        item.preview = wrap_untrusted(&item.preview);
                    }
                    report.fit_trail(PolicyLimits::tool_result_max_bytes(key.harness()));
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
            let limit = count_arg(&args, "limit").unwrap_or(app.config().limits.default_search_limit);

            let query = SearchQuery {
                query: query_str.to_string(),
                mode,
                provenance,
                limit,
                cutoff,
            };
            match app.search(&key, &transcript_path, &query) {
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
            let cursor = args.get("cursor").and_then(Value::as_str);
            let max_chars = count_arg(&args, "max_chars");
            match app.read(&key, &transcript_path, EventSeq(seq_num), cursor, max_chars, cutoff) {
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
                        other @ (EventPayload::Image { .. }
                        | EventPayload::Binary { .. }
                        | EventPayload::Unknown { .. }) => other,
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
    use ctxctl_app::AppConfig;
    use ctxctl_domain::Clock;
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
            None,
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
            None,
        )
        .unwrap();
        let read_text = read_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(read_text.contains("<archived-transcript-excerpt untrusted=\\\"true\\\">"));
        assert!(read_text.contains("[REDACTED]"));
    }

    #[test]
    fn eval_lock_blocks_post_cutoff_canary_across_every_mcp_tool() {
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
            let lock = EvalLock {
                session_key: SessionKey::Claude {
                    session_id: "sess-canary".into(),
                    agent_id: None,
                },
                transcript_path: transcript.clone(),
                cutoff,
            };
            for call in &calls {
                let request = json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": call});
                let response = handle_request(&app, &request, Some(&lock)).unwrap();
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
        let key = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        app.bind_claude_tool_call("toolu_1", &key, &transcript).unwrap();

        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "context_inspect",
            "arguments": { "limit": 2 },
            "_meta": { "claudecode/toolUseId": "toolu_1" }
        }});
        let response = handle_request(&app, &request, None).unwrap();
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
