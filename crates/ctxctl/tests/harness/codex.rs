use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::harness::{Compaction, Harness, LimitFiles, Machine, plugin_repo, run};
use crate::model::{Call, Reply, Request, Say, typed_events};

pub struct Codex;

/// Low enough for one large reply to trigger compaction, high enough that nothing else does.
pub const COMPACT_AT: u64 = 100_000;

impl Harness for Codex {
    fn bin(&self) -> &'static str {
        "codex"
    }

    fn install(&self, machine: &Machine, model_url: &str) {
        machine.write_home(
            ".codex/config.toml",
            &format!(
                r#"model = "gpt-6.2-sol"
model_provider = "mock"
model_auto_compact_token_limit = {COMPACT_AT}

[model_providers.mock]
name = "mock"
base_url = "{model_url}/v1"
wire_api = "responses"
env_key = "MOCK_KEY"
"#
            ),
        );
        let mut add_marketplace = machine.command();
        add_marketplace
            .args(["plugin", "marketplace", "add"])
            .arg(plugin_repo());
        run(add_marketplace);
        let mut add_plugin = machine.command();
        add_plugin.args(["plugin", "add", "ctxctl@ctxctl"]);
        run(add_plugin);
    }

    fn prompt(&self, machine: &Machine, _model_url: &str, resume: Option<&str>, prompt: &str) -> Command {
        let mut cmd = machine.command();
        cmd.env("MOCK_KEY", "mock").arg("exec");
        if resume.is_some() {
            cmd.arg("resume");
        }
        cmd.args([
            "--json",
            "--skip-git-repo-check",
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-bypass-hook-trust",
        ]);
        cmd.args(resume).arg(prompt);
        cmd
    }

    fn session_id(&self, stdout: &str) -> Option<String> {
        stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find_map(|e| e["thread_id"].as_str().map(str::to_string))
    }

    fn is_model_turn(&self, request: &Request) -> bool {
        request.path.starts_with("/v1/responses")
    }

    fn side_response(&self, _request: &Request) -> Value {
        json!({ "models": [] })
    }

    fn encode(&self, turn: usize, reply: &Reply) -> String {
        let item = match &reply.say {
            Say::Text(text) => json!({
                "type": "message", "role": "assistant", "id": format!("msg_{turn}"),
                "content": [{"type": "output_text", "text": text}]
            }),
            Say::Calls(calls) => json!({
                "type": "custom_tool_call", "name": "exec", "call_id": format!("call_{turn}"),
                "input": calls.iter().map(script).collect::<String>()
            }),
        };
        let response = format!("resp_{turn}");
        typed_events([
            json!({"type":"response.created","response":{"id":response}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":response,"usage":{
                "input_tokens": reply.input_tokens, "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": reply.input_tokens + 5
            }}}),
        ])
    }

    fn tool_results(&self, request: &Request) -> Vec<String> {
        let items = request.body["input"].as_array().into_iter().flatten();
        items
            .filter(|i| i["type"] == "custom_tool_call_output")
            .flat_map(|i| i["output"].as_array().into_iter().flatten())
            .filter_map(|part| part["text"].as_str().map(str::to_string))
            .collect()
    }

    fn compaction(&self) -> Compaction {
        Compaction::OverLimit(COMPACT_AT + 1)
    }
}

/// Codex's model calls tools from a script. A failed call throws, so each is caught on its own.
fn script(call: &Call) -> String {
    let patch = |body: String| {
        let patch = json!(format!("*** Begin Patch\n{body}*** End Patch"));
        format!("tools.apply_patch({patch})")
    };
    let call = match call {
        Call::Read { path } => format!("tools.exec_command({})", json!({"cmd": format!("cat {path}")})),
        Call::Shell { command } => format!("tools.exec_command({})", json!({"cmd": command})),
        Call::Write { path, content } => patch(format!("*** Add File: {path}\n+{content}\n")),
        Call::Edit { path, old, new } => patch(format!("*** Update File: {path}\n@@\n-{old}\n+{new}\n")),
        Call::Ctxctl { tool, args } => format!("tools.mcp__ctxctl__{tool}({args}).then(r => r.content[0].text)"),
        Call::Native { tool, args } => format!("tools.{tool}({args})"),
    };
    format!("try {{ text(await {call}) }} catch (e) {{ text(String(e)) }}\n")
}

impl LimitFiles for Codex {
    fn limit_context(&self, machine: &Machine, user: u64, project: u64) -> &'static str {
        let limit = |tokens| format!("model_auto_compact_token_limit = {tokens}\n");
        let config = fs::read_to_string(machine.home().join(".codex/config.toml")).unwrap();
        let config = config.replace(&limit(COMPACT_AT), &limit(user));
        let trust = format!("[projects.{:?}]\ntrust_level = \"trusted\"\n", machine.project());
        machine.write_home(".codex/config.toml", &format!("{config}\n{trust}"));
        machine.write_project(".codex/config.toml", &limit(project));
        "project config.toml"
    }
}

/// What Codex says of ctxctl's hooks. It drops a request that it hasn't answered when its input ends.
pub fn hooks(machine: &Machine) -> Vec<Value> {
    let mut cmd = machine.command();
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut server = cmd.spawn().unwrap();
    let mut stdin = server.stdin.take().unwrap();
    for request in [
        json!({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "test", "version": "0"}}}),
        json!({"method": "initialized"}),
        json!({"id": 2, "method": "hooks/list", "params": {"cwds": ["/"]}}),
    ] {
        writeln!(stdin, "{request}").unwrap();
    }
    let answer = BufReader::new(server.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .find(|message| message["id"] == 2)
        .unwrap();
    drop(stdin);
    server.wait().unwrap();
    answer["result"]["data"][0]["hooks"].as_array().unwrap().clone()
}
