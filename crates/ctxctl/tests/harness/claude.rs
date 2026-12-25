use std::fs;
use std::process::Command;

use serde_json::{Value, json};

use crate::harness::{Compaction, Harness, LimitFiles, Machine, ReportedWindows, Subagents, plugin_repo, run};
use crate::model::{Call, Reply, Request, Say, typed_events};

/// Holds the model for the next run. A resumed session keeps its own unless a flag names another.
const MODEL: &str = "model";

pub struct Claude;

impl Harness for Claude {
    fn bin(&self) -> &'static str {
        "claude"
    }

    fn install(&self, machine: &Machine, _model_url: &str) {
        self.switch_model(machine, "claude-opus-5-6");
    }

    fn install_in_settings(&self, machine: &Machine) {
        let repo = plugin_repo();
        for args in [
            ["marketplace", "add", repo.to_str().unwrap()].as_slice(),
            &["install", "ctxctl@ctxctl"],
        ] {
            let mut plugin = machine.command();
            plugin.arg("plugin").args(args);
            run(plugin);
        }
    }

    fn prompt(&self, machine: &Machine, model_url: &str, resume: Option<&str>, prompt: &str) -> Command {
        let mut cmd = machine.command();
        cmd.env("ANTHROPIC_BASE_URL", model_url)
            .env("ANTHROPIC_API_KEY", "sk-ant-mock")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .args(["--output-format", "json", "--model"])
            .arg(fs::read_to_string(machine.home().join(MODEL)).unwrap())
            .args(["--permission-mode", "bypassPermissions", "--plugin-dir"])
            .arg(plugin_repo().join("plugin"));
        if let Some(id) = resume {
            cmd.args(["--resume", id]);
        }
        cmd.args(["-p", prompt]);
        cmd
    }

    fn session_id(&self, stdout: &str) -> Option<String> {
        let result: Value = serde_json::from_str(stdout.trim()).ok()?;
        result["session_id"].as_str().map(str::to_string)
    }

    fn is_model_turn(&self, request: &Request) -> bool {
        request.path.starts_with("/v1/messages") && !request.path.contains("count_tokens")
    }

    fn side_response(&self, _request: &Request) -> Value {
        json!({ "input_tokens": 1_000 })
    }

    fn encode(&self, turn: usize, reply: &Reply) -> String {
        let (blocks, stop_reason) = match &reply.say {
            Say::Text(text) => (
                vec![(
                    json!({"type":"text","text":""}),
                    json!({"type":"text_delta","text":text}),
                )],
                "end_turn",
            ),
            Say::Calls(calls) => (
                calls
                    .iter()
                    .enumerate()
                    .map(|(i, call)| {
                        let (name, input) = tool_use(call);
                        (
                            json!({"type":"tool_use","id":format!("toolu_mock_{turn}_{i}"),"name":name,"input":{}}),
                            json!({"type":"input_json_delta","partial_json":input.to_string()}),
                        )
                    })
                    .collect(),
                "tool_use",
            ),
        };
        let usage = json!({
            "input_tokens": reply.input_tokens,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "output_tokens": 5
        });
        let mut events = vec![json!({
            "type": "message_start",
            "message": {
                "id": format!("msg_mock_{turn}"), "type": "message", "role": "assistant",
                "model": "claude-opus-5-6", "content": [], "stop_reason": null, "usage": usage
            }
        })];
        for (index, (block, delta)) in blocks.into_iter().enumerate() {
            events.extend([
                json!({"type":"content_block_start","index":index,"content_block":block}),
                json!({"type":"content_block_delta","index":index,"delta":delta}),
                json!({"type":"content_block_stop","index":index}),
            ]);
        }
        events.extend([
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":usage}),
            json!({"type":"message_stop"}),
        ]);
        typed_events(events)
    }

    fn tool_results(&self, request: &Request) -> Vec<String> {
        let blocks = request.body["messages"].as_array().into_iter().flatten();
        blocks
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                let content = &b["content"];
                let text = content.as_str().or_else(|| content[0]["text"].as_str());
                text.unwrap_or_default().to_string()
            })
            .collect()
    }

    fn compaction(&self) -> Compaction {
        Compaction::Command("/compact")
    }
}

fn tool_use(call: &Call) -> (String, Value) {
    match call {
        Call::Read { path } => ("Read".into(), json!({"file_path": path})),
        Call::Write { path, content } => ("Write".into(), json!({"file_path": path, "content": content})),
        Call::Edit { path, old, new } => (
            "Edit".into(),
            json!({"file_path": path, "old_string": old, "new_string": new}),
        ),
        Call::Shell { command } => ("Bash".into(), json!({"command": command})),
        Call::Ctxctl { tool, args } => (format!("mcp__plugin_ctxctl_ctxctl__{tool}"), args.clone()),
        Call::Native { tool, args } => ((*tool).into(), args.clone()),
    }
}

fn agent(subagent_type: &str, prompt: &str) -> Call {
    Call::Native {
        tool: "Agent",
        args: json!({
            "description": "a subagent",
            "prompt": prompt,
            "subagent_type": subagent_type,
            "run_in_background": false
        }),
    }
}

impl Subagents for Claude {
    fn subagent(&self, prompt: &str) -> Call {
        agent("general-purpose", prompt)
    }
}

impl ReportedWindows for Claude {
    fn switch_model(&self, machine: &Machine, model: &str) {
        machine.write_home(MODEL, model);
    }

    fn subagent_on(&self, machine: &Machine, model: &str, prompt: &str) -> Call {
        let definition = format!("---\nname: {model}\ndescription: a subagent\nmodel: {model}\n---\nDo it.\n");
        machine.write_project(&format!(".claude/agents/{model}.md"), &definition);
        agent(model, prompt)
    }
}

impl LimitFiles for Claude {
    fn limit_context(&self, machine: &Machine, user: u64, project: u64) -> &'static str {
        let settings = |tokens| json!({ "autoCompactWindow": tokens }).to_string();
        machine.write_home(".claude/settings.json", &settings(user));
        machine.write_project(".claude/settings.json", &settings(project));
        "project settings.json"
    }
}
