//! A scripted model behind a local HTTP server, standing in for the vendor's API.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use serde_json::Value;
use tiny_http::{Header, Response, Server};

use crate::harness::Harness;

/// A tool call, translated by each harness into its own tool names and arguments.
#[derive(Clone, Debug)]
pub enum Call {
    Read {
        path: String,
    },
    Write {
        path: String,
        content: String,
    },
    Edit {
        path: String,
        old: String,
        new: String,
    },
    Shell {
        command: String,
    },
    Ctxctl {
        tool: &'static str,
        args: Value,
    },
    /// A tool of the harness's own, by its own name.
    Native {
        tool: &'static str,
        args: Value,
    },
}

/// What the model says on one turn.
#[derive(Clone, Debug)]
pub enum Say {
    Text(String),
    Calls(Vec<Call>),
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub say: Say,
    /// Context size the reply reports, which drives the meter and auto-compaction.
    pub input_tokens: u64,
}

impl Reply {
    pub fn text(text: &str) -> Self {
        Self::new(Say::Text(text.into()))
    }

    pub fn calls(calls: impl IntoIterator<Item = Call>) -> Self {
        Self::new(Say::Calls(calls.into_iter().collect()))
    }

    pub fn with_input_tokens(mut self, tokens: u64) -> Self {
        self.input_tokens = tokens;
        self
    }

    fn new(say: Say) -> Self {
        Self {
            say,
            input_tokens: 1_000,
        }
    }
}

/// One request the harness sent, which is exactly what the model would have seen.
#[derive(Clone, Debug)]
pub struct Request {
    pub path: String,
    pub body: Value,
}

impl Request {
    /// Every string in the request, so a check doesn't depend on where a harness puts injected text.
    pub fn text(&self) -> String {
        fn collect(value: &Value, out: &mut String) {
            match value {
                Value::String(s) => {
                    out.push_str(s);
                    out.push('\n');
                }
                Value::Array(items) => items.iter().for_each(|v| collect(v, out)),
                Value::Object(map) => map.values().for_each(|v| collect(v, out)),
                Value::Null | Value::Bool(_) | Value::Number(_) => {}
            }
        }
        let mut out = String::new();
        collect(&self.body, &mut out);
        out
    }
}

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    requests: Vec<Request>,
    unscripted: Vec<Request>,
}

pub struct Model {
    server: Arc<Server>,
    script: Arc<Mutex<Script>>,
    worker: Option<JoinHandle<()>>,
}

impl Model {
    pub fn start(harness: &'static dyn Harness) -> Self {
        let server = Arc::new(Server::http("127.0.0.1:0").expect("bind the model server"));
        let script = Arc::new(Mutex::new(Script::default()));
        let worker = thread::spawn({
            let (server, script) = (server.clone(), script.clone());
            move || serve(harness, &server, &script)
        });
        Self {
            server,
            script,
            worker: Some(worker),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.server.server_addr())
    }

    pub fn queue(&self, replies: impl IntoIterator<Item = Reply>) {
        self.script.lock().unwrap().replies.extend(replies);
    }

    pub fn requests(&self) -> Vec<Request> {
        self.script.lock().unwrap().requests.clone()
    }

    /// Fails when the harness made more or fewer model calls than the test scripted.
    pub fn assert_script_finished(&self) {
        let script = self.script.lock().unwrap();
        assert!(
            script.replies.is_empty() && script.unscripted.is_empty(),
            "the harness left {} scripted replies unused and made unscripted requests ending in {:?}",
            script.replies.len(),
            script
                .unscripted
                .iter()
                .map(|r| r.text().lines().rev().take(8).map(str::to_string).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        );
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(worker) = self.worker.take() {
            let served = worker.join();
            assert!(served.is_ok() || std::thread::panicking(), "the model server panicked");
        }
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a CLI can hang up early, and the test then fails on what the model received"
)]
fn serve(harness: &dyn Harness, server: &Server, script: &Mutex<Script>) {
    for mut http in server.incoming_requests() {
        let mut raw = String::new();
        let _ = http.as_reader().read_to_string(&mut raw);
        let request = Request {
            path: http.url().to_string(),
            body: serde_json::from_str(&raw).unwrap_or(Value::Null),
        };
        let (content_type, body) = if harness.is_model_turn(&request) {
            let mut script = script.lock().unwrap();
            script.requests.push(request.clone());
            let turn = script.requests.len();
            let reply = script.replies.pop_front().unwrap_or_else(|| {
                script.unscripted.push(request);
                Reply::text("unscripted")
            });
            ("text/event-stream", harness.encode(turn, &reply))
        } else {
            ("application/json", harness.side_response(&request).to_string())
        };
        let header = Header::from_bytes("content-type", content_type).expect("static header");
        let _ = http.respond(Response::from_string(body).with_header(header));
    }
}

/// Server-sent events in the `event:`/`data:` form that Anthropic and OpenAI both use.
pub fn typed_events(events: impl IntoIterator<Item = Value>) -> String {
    events
        .into_iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or_default()))
        .collect()
}
