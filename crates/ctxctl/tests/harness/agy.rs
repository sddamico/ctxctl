use std::process::Command;

use serde_json::{Value, json};

use crate::harness::{Compaction, Harness, Machine, Session, plugin_repo, run};
use crate::model::{Call, Reply, Request, Say};

pub struct Agy;

impl Harness for Agy {
    fn bin(&self) -> &'static str {
        "agy"
    }

    fn install(&self, machine: &Machine, _model_url: &str) {
        machine.write_home(
            ".gemini/antigravity-cli/settings.json",
            &json!({"modelProvider": "gemini"}).to_string(),
        );
        let mut install = machine.command();
        install.args(["plugin", "install"]).arg(plugin_repo().join("plugin"));
        run(install);
    }

    fn prompt(&self, machine: &Machine, model_url: &str, resume: Option<&str>, prompt: &str) -> Command {
        let mut cmd = machine.command();
        cmd.env("GOOGLE_GEMINI_BASE_URL", model_url)
            .env("GEMINI_API_KEY", "mock")
            // A prompt starts an updater that replaces the installed binary. Its lock is in the home, so the
            // updaters of parallel tests write over each other's download while other tests run the binary.
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
            .args([
                "--model",
                "gemini-4-neon-high",
                "--no-server",
                "--dangerously-skip-permissions",
                "--output-format",
                "json",
            ]);
        if let Some(id) = resume {
            cmd.args(["--conversation", id]);
        }
        cmd.args(["-p", prompt]);
        cmd
    }

    fn session_id(&self, stdout: &str) -> Option<String> {
        let result: Value = serde_json::from_str(stdout.trim()).ok()?;
        result["conversation_id"].as_str().map(str::to_string)
    }

    fn is_model_turn(&self, request: &Request) -> bool {
        request.path.contains(":streamGenerateContent")
    }

    fn side_response(&self, _request: &Request) -> Value {
        json!({
            "totalTokens": 1_000,
            "candidates": [{"content": {"role": "model", "parts": [{"text": "mock"}]}, "finishReason": "STOP"}]
        })
    }

    fn encode(&self, _turn: usize, reply: &Reply) -> String {
        let parts: Vec<Value> = match &reply.say {
            Say::Text(text) => vec![json!({ "text": text })],
            Say::Calls(calls) => calls
                .iter()
                .map(|c| json!({ "functionCall": function_call(c) }))
                .collect(),
        };
        let chunk = json!({
            "candidates": [{"index": 0, "content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
            "usageMetadata": {
                "promptTokenCount": reply.input_tokens,
                "candidatesTokenCount": 5,
                "totalTokenCount": reply.input_tokens + 5
            }
        });
        format!("data: {chunk}\n\n")
    }

    fn tool_results(&self, request: &Request) -> Vec<String> {
        let contents = request.body["contents"].as_array().into_iter().flatten();
        contents
            .flat_map(|c| c["parts"].as_array().into_iter().flatten())
            .filter_map(|p| p.get("functionResponse"))
            .map(|r| {
                let response = &r["response"];
                let text = response["output"].as_str().or(response["result"].as_str());
                text.map_or_else(|| response.to_string(), str::to_string)
            })
            .collect()
    }

    fn compaction(&self) -> Compaction {
        Compaction::Command("/compact")
    }
}

fn function_call(call: &Call) -> Value {
    let (name, args) = match call {
        Call::Read { path } => ("read_file", json!({"Path": path})),
        Call::Write { path, content } => (
            "write_file",
            json!({"Path": path, "Content": content, "Overwrite": true}),
        ),
        Call::Edit { path, old, new } => ("edit_file", json!({"Path": path, "Target": old, "Replacement": new})),
        Call::Shell { command } => (
            "run_command",
            json!({"CommandLine": command, "WaitMsBeforeAsync": 5_000, "toolSummary": "Running a command"}),
        ),
        Call::Ctxctl { tool, args } => (
            "call_mcp_tool",
            json!({"ServerName": "ctxctl_ctxctl", "ToolName": tool, "Arguments": args}),
        ),
        Call::Native { tool, args } => (*tool, args.clone()),
    };
    json!({ "name": name, "args": args })
}

#[test]
#[ignore = "needs the harness CLIs installed"]
fn a_prompt_checks_for_no_update() {
    let mut session = Session::new(&Agy);
    session.prompt("hello", [Reply::text("hi")]);
    let data = session.machine.home().join(".gemini/antigravity-cli");
    assert!(data.join("conversations").exists(), "agy keeps its data elsewhere now");
    for trace in ["last_check.timestamp", "updater"] {
        assert!(!data.join(trace).exists(), "agy looked for an update: {trace}");
    }
}
