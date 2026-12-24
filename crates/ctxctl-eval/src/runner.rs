use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use ctxctl_domain::{Harness, ModelCatalog, UsageSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::bootstrap::{BootstrapResult, PairedObservation, session_cluster_bootstrap};
use crate::gates::{EvalGates, GateDecision};
use crate::probes::{EvalProbe, ProbeCategory, ReplayWindow, score_answer_deterministic};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvalArm {
    NativeCompact,
    NativePlusLookup,
    ClearNoLookup,
    ClearPlusLookup,
}

impl EvalArm {
    pub fn as_str(self) -> &'static str {
        match self {
            EvalArm::NativeCompact => "native-compact",
            EvalArm::NativePlusLookup => "native+lookup",
            EvalArm::ClearNoLookup => "clear-no-lookup",
            EvalArm::ClearPlusLookup => "clear+lookup",
        }
    }

    pub fn uses_lookup(self) -> bool {
        matches!(self, EvalArm::NativePlusLookup | EvalArm::ClearPlusLookup)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeRunRecord {
    pub window_id: String,
    pub session_id: String,
    pub probe_id: String,
    pub category: ProbeCategory,
    pub compaction_k: usize,
    pub arm: EvalArm,
    pub score: f64,
    pub cost_usd: f64,
    pub answer_preview: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalRunReport {
    #[serde(default)]
    pub harness: Option<Harness>,
    pub model: String,
    pub gates: EvalGates,
    pub records: Vec<ProbeRunRecord>,
    pub stage1_vs_native: BootstrapResult,
    pub stage2_vs_stage1_all: BootstrapResult,
    pub stage2_vs_stage1_k3: BootstrapResult,
    pub stage1_identifier_acc_pct: f64,
    pub stage1_decision: GateDecision,
    pub stage2_decision: GateDecision,
}

fn build_prompt(window: &ReplayWindow, probe: &EvalProbe, arm: EvalArm, lookup_hint: &str) -> String {
    let context_body = match arm {
        EvalArm::NativeCompact => window.native_summary.clone(),
        EvalArm::NativePlusLookup => format!("{}\n\n{}", window.native_summary, window.stage1_injection),
        EvalArm::ClearNoLookup | EvalArm::ClearPlusLookup => window.domain_checkpoint.clone(),
    };
    let hint = if arm.uses_lookup() {
        lookup_hint
    } else {
        "Answer solely from the compacted context below. Do not run shell commands or inspect files."
    };
    format!(
        "You are continuing a compacted coding session. {hint}\n\n\
         <compacted-context>\n{context_body}\n</compacted-context>\n\n\
         Question: {}\n\
         Answer concisely and quote exact file paths, keys, and identifiers verbatim.",
        probe.question
    )
}

struct ProbeCommandInput<'a> {
    ctxctl_bin: &'a Path,
    eval_state_dir: &'a Path,
    model: &'a str,
    window: &'a ReplayWindow,
    arm: EvalArm,
    prompt: &'a str,
}

struct PreparedProbe {
    command: Command,
    /// Keeps per-probe scratch files alive until the child process exits.
    _scratch: TempDir,
}

trait ProbeDriver {
    fn lookup_hint(&self) -> &'static str;
    fn build_command(&self, input: &ProbeCommandInput<'_>) -> Result<PreparedProbe, String>;
    fn parse_output(&self, stdout: &str, model: &str) -> (String, f64);
}

fn probe_driver(harness: Harness) -> &'static dyn ProbeDriver {
    match harness {
        Harness::Claude => &ClaudeDriver,
        Harness::Codex => &CodexDriver,
        Harness::Agy => &AgyDriver,
    }
}

fn eval_mcp_args(window: &ReplayWindow, reader: Harness) -> [String; 9] {
    [
        "mcp".to_string(),
        "--eval-session".to_string(),
        window.session_id.clone(),
        "--eval-transcript".to_string(),
        window.transcript_path.to_string_lossy().into_owned(),
        "--eval-cutoff".to_string(),
        window.cutoff_seq.0.to_string(),
        "--eval-reader".to_string(),
        reader.as_str().to_string(),
    ]
}

fn prepare_probe(
    harness: Harness,
    ctxctl_bin: &Path,
    eval_state_dir: &Path,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<PreparedProbe, String> {
    let driver = probe_driver(harness);
    let prompt = build_prompt(window, probe, arm, driver.lookup_hint());
    driver.build_command(&ProbeCommandInput {
        ctxctl_bin,
        eval_state_dir,
        model,
        window,
        arm,
        prompt: &prompt,
    })
}

fn run_prepared_probe(
    harness: Harness,
    mut prepared: PreparedProbe,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<ProbeRunRecord, String> {
    let label = harness.as_str();
    let out = prepared
        .command
        .output()
        .map_err(|e| format!("failed to launch {label}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{label} exited {}: {}", out.status, stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (answer, cost_usd) = probe_driver(harness).parse_output(&stdout, model);
    let score = score_answer_deterministic(probe, &answer);

    Ok(ProbeRunRecord {
        window_id: window.window_id.clone(),
        session_id: window.session_id.clone(),
        probe_id: probe.probe_id.clone(),
        category: probe.category,
        compaction_k: window.compaction_k,
        arm,
        score,
        cost_usd,
        answer_preview: answer.chars().take(240).collect(),
    })
}

/// Dispatch one isolated single-probe turn to the selected harness (`claude`, `codex`, or `agy`).
pub fn execute_probe(
    harness: Harness,
    ctxctl_bin: &Path,
    eval_state_dir: &Path,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<ProbeRunRecord, String> {
    let prepared = prepare_probe(harness, ctxctl_bin, eval_state_dir, model, window, probe, arm)?;
    run_prepared_probe(harness, prepared, model, window, probe, arm)
}

struct ClaudeDriver;

impl ProbeDriver for ClaudeDriver {
    fn lookup_hint(&self) -> &'static str {
        "You have read-only archive tools (`mcp__ctxctl__context_search`, `mcp__ctxctl__context_read`, `mcp__ctxctl__context_inspect`) scoped to this session before compaction. Use them whenever the summary omits exact paths, IDs, or details."
    }

    fn build_command(&self, input: &ProbeCommandInput<'_>) -> Result<PreparedProbe, String> {
        let tmp_dir = TempDir::new().map_err(|e| e.to_string())?;
        let mcp_cfg = tmp_dir.path().join("mcp.json");
        let mcp_json = if input.arm.uses_lookup() {
            json!({
                "mcpServers": {
                    "ctxctl": {
                        "command": input.ctxctl_bin,
                        "args": eval_mcp_args(input.window, Harness::Claude),
                        "alwaysLoad": true,
                        "env": {
                            "CTXCTL_STATE_DIR": input.eval_state_dir
                        }
                    }
                }
            })
        } else {
            json!({ "mcpServers": {} })
        };
        fs::write(&mcp_cfg, serde_json::to_string(&mcp_json).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;

        let mut cmd = Command::new("claude");
        cmd.current_dir(tmp_dir.path()).args([
            "-p",
            "--model",
            input.model,
            "--output-format",
            "json",
            "--no-session-persistence",
            "--dangerously-skip-permissions",
            "--strict-mcp-config",
        ]);
        cmd.arg("--mcp-config").arg(&mcp_cfg);
        // Disable built-in filesystem/shell tools so the model can't read live repo files on disk.
        cmd.args(["--tools", ""]);
        if input.arm.uses_lookup() {
            cmd.args([
                "--allowed-tools",
                "mcp__ctxctl__context_inspect,mcp__ctxctl__context_search,mcp__ctxctl__context_read",
            ]);
        }
        cmd.arg("--").arg(input.prompt);

        Ok(PreparedProbe {
            command: cmd,
            _scratch: tmp_dir,
        })
    }

    fn parse_output(&self, stdout: &str, _model: &str) -> (String, f64) {
        parse_claude_json(stdout)
    }
}

struct CodexDriver;

impl ProbeDriver for CodexDriver {
    fn lookup_hint(&self) -> &'static str {
        "You have read-only archive tools from the `ctxctl` MCP server (`context_search`, `context_read`, `context_inspect`) scoped to this session before compaction. Use them whenever the summary omits exact paths, IDs, or details."
    }

    fn build_command(&self, input: &ProbeCommandInput<'_>) -> Result<PreparedProbe, String> {
        let tmp_dir = TempDir::new().map_err(|e| e.to_string())?;
        let mut cmd = Command::new("codex");
        cmd.args([
            "exec",
            "--ignore-user-config",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--json",
            "-C",
        ]);
        cmd.arg(tmp_dir.path());
        cmd.args([
            "-m",
            input.model,
            "-c",
            "approval_policy=\"never\"",
            "-c",
            "model_reasoning_effort=\"medium\"",
            "-c",
            "features.shell_tool=false",
            "-c",
            "features.unified_exec=false",
            "-c",
            "features.plugins=false",
            "-c",
            "features.apps=false",
        ]);

        if input.arm.uses_lookup() {
            let bin_toml = serde_json::to_string(&input.ctxctl_bin.to_string_lossy()).map_err(|e| e.to_string())?;
            let args_toml =
                serde_json::to_string(&eval_mcp_args(input.window, Harness::Codex)).map_err(|e| e.to_string())?;
            let state_toml =
                serde_json::to_string(&input.eval_state_dir.to_string_lossy()).map_err(|e| e.to_string())?;
            cmd.args([
                "-c",
                &format!("mcp_servers.ctxctl.command={bin_toml}"),
                "-c",
                &format!("mcp_servers.ctxctl.args={args_toml}"),
                "-c",
                &format!("mcp_servers.ctxctl.env.CTXCTL_STATE_DIR={state_toml}"),
            ]);
        }
        cmd.arg(input.prompt);

        Ok(PreparedProbe {
            command: cmd,
            _scratch: tmp_dir,
        })
    }

    fn parse_output(&self, stdout: &str, model: &str) -> (String, f64) {
        parse_codex_exec_jsonl(stdout, model)
    }
}

struct AgyDriver;

impl ProbeDriver for AgyDriver {
    fn lookup_hint(&self) -> &'static str {
        "You have read-only archive tools from the `ctxctl-eval_archive` MCP server (`context_search`, `context_read`, `context_inspect`) scoped to this session before compaction. Call them via `call_mcp_tool` with `ServerName: \"ctxctl-eval_archive\"` whenever the summary omits exact paths, IDs, or details. Do not call `ctxctl_ctxctl` or any filesystem/shell tools."
    }

    fn build_command(&self, input: &ProbeCommandInput<'_>) -> Result<PreparedProbe, String> {
        let tmp_dir = TempDir::new().map_err(|e| e.to_string())?;
        let plugin_dir = tmp_dir.path().join(".agents").join("plugins").join("ctxctl-eval");
        fs::create_dir_all(&plugin_dir).map_err(|e| e.to_string())?;
        fs::write(
            plugin_dir.join("plugin.json"),
            serde_json::to_string(&json!({ "name": "ctxctl-eval" })).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        if input.arm.uses_lookup() {
            let mcp_cfg = json!({
                "mcpServers": {
                    "archive": {
                        "command": input.ctxctl_bin,
                        "args": eval_mcp_args(input.window, Harness::Agy),
                        "env": {
                            "CTXCTL_STATE_DIR": input.eval_state_dir
                        }
                    }
                }
            });
            fs::write(
                plugin_dir.join("mcp_config.json"),
                serde_json::to_string(&mcp_cfg).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        }

        let guard_script = if input.arm.uses_lookup() {
            r#"import json, sys
data = json.load(sys.stdin)
tc = data.get("toolCall") or {}
name = tc.get("name") or ""
args = tc.get("args") or {}
ok = (
    (name == "call_mcp_tool" and args.get("ServerName") == "ctxctl-eval_archive")
    or (
        name == "read_file"
        and "/mcp/ctxctl-eval_archive/" in str(args.get("Path", ""))
        and str(args.get("Path", "")).endswith(".json")
    )
)
if ok:
    print(json.dumps({"decision": "allow"}))
else:
    print(json.dumps({"decision": "deny", "reason": "eval sandbox: only ctxctl-eval_archive is allowed"}))
"#
        } else {
            r#"import json
print(json.dumps({"decision": "deny", "reason": "eval sandbox: no tools allowed on baseline arm"}))
"#
        };
        fs::write(plugin_dir.join("guard.py"), guard_script).map_err(|e| e.to_string())?;

        let hooks_cfg = json!({
            "eval-isolation": {
                "PreToolUse": [
                    {
                        "matcher": "*",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "python3 ./guard.py",
                                "timeout": 10
                            }
                        ]
                    }
                ]
            }
        });
        fs::write(
            plugin_dir.join("hooks.json"),
            serde_json::to_string(&hooks_cfg).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;

        let mut cmd = Command::new("agy");
        cmd.current_dir(tmp_dir.path()).env("CTXCTL_AGY_METER", "0").args([
            "--model",
            input.model,
            "--output-format",
            "json",
            "--disable-slash-commands",
            "--dangerously-skip-permissions",
            "-p",
            input.prompt,
        ]);

        Ok(PreparedProbe {
            command: cmd,
            _scratch: tmp_dir,
        })
    }

    fn parse_output(&self, stdout: &str, model: &str) -> (String, f64) {
        parse_agy_json(stdout, model)
    }
}

fn parse_claude_json(stdout: &str) -> (String, f64) {
    let parsed: Value = serde_json::from_str(stdout).unwrap_or_else(|_| json!({ "result": stdout }));
    let answer = parsed.get("result").and_then(Value::as_str).unwrap_or("").to_string();
    let cost_usd = parsed.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    (answer, cost_usd)
}

fn parse_codex_exec_jsonl(stdout: &str, model: &str) -> (String, f64) {
    let mut final_answer: Option<String> = None;
    let mut last_message = String::new();
    let mut total_usage = UsageSnapshot::default();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("item.completed") => {
                if let Some(item) = v.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("agent_message")
                    && let Some(text) = item.get("text").and_then(Value::as_str)
                {
                    if item.get("phase").and_then(Value::as_str) == Some("final_answer") {
                        final_answer = Some(text.to_string());
                    }
                    last_message = text.to_string();
                }
            }
            Some("turn.completed") => {
                if let Some(u) = v.get("usage") {
                    let turn = UsageSnapshot::from_codex(
                        u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                        u.get("cached_input_tokens").and_then(Value::as_u64).unwrap_or(0),
                        u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                    );
                    total_usage.add_cumulative(turn);
                }
            }
            _ => {}
        }
    }
    let answer = final_answer.unwrap_or(last_message);
    let cost_usd = ModelCatalog
        .lookup(model)
        .map(|spec| spec.estimate_cost_usd(total_usage))
        .unwrap_or(0.0);
    (answer, cost_usd)
}

fn parse_agy_json(stdout: &str, model: &str) -> (String, f64) {
    let parsed: Value = serde_json::from_str(stdout).unwrap_or_else(|_| json!({ "response": stdout }));
    let answer = parsed.get("response").and_then(Value::as_str).unwrap_or("").to_string();
    let cost_usd = parsed
        .get("usage")
        .and_then(|u| {
            let usage = UsageSnapshot::from_agy(
                u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                u.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0),
                u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
            );
            ModelCatalog.lookup(model).map(|spec| spec.estimate_cost_usd(usage))
        })
        .unwrap_or(0.0);
    (answer, cost_usd)
}

pub fn aggregate_report(harness: Harness, model: String, records: Vec<ProbeRunRecord>) -> EvalRunReport {
    let gates = EvalGates::default();
    let mut by_probe: BTreeMap<String, BTreeMap<EvalArm, &ProbeRunRecord>> = BTreeMap::new();
    for rec in &records {
        by_probe.entry(rec.probe_id.clone()).or_default().insert(rec.arm, rec);
    }

    let mut stage1_pairs = Vec::new();
    let mut stage2_all_pairs = Vec::new();
    let mut stage2_k3_pairs = Vec::new();
    let mut stage1_id_scores = Vec::new();
    let mut stage1_trail = Vec::new();
    let mut stage2_trail = Vec::new();
    let mut stage1_cost = 0.0;
    let mut stage2_cost = 0.0;

    for arms in by_probe.values() {
        if let (Some(base), Some(s1)) = (arms.get(&EvalArm::NativeCompact), arms.get(&EvalArm::NativePlusLookup)) {
            stage1_pairs.push(PairedObservation {
                session_id: base.session_id.clone(),
                probe_id: base.probe_id.clone(),
                baseline_score: base.score,
                treatment_score: s1.score,
            });
        }
        if let Some(s1) = arms.get(&EvalArm::NativePlusLookup) {
            stage1_cost += s1.cost_usd;
            if s1.category == ProbeCategory::ExactIdentifier {
                stage1_id_scores.push(s1.score);
            }
            if s1.category == ProbeCategory::ArtifactTrail {
                stage1_trail.push(s1.score);
            }
        }
        if let (Some(s1), Some(s2)) = (
            arms.get(&EvalArm::NativePlusLookup),
            arms.get(&EvalArm::ClearPlusLookup),
        ) {
            stage2_cost += s2.cost_usd;
            if s2.category == ProbeCategory::ArtifactTrail {
                stage2_trail.push(s2.score);
            }
            let pair = PairedObservation {
                session_id: s1.session_id.clone(),
                probe_id: s1.probe_id.clone(),
                baseline_score: s1.score,
                treatment_score: s2.score,
            };
            if s1.compaction_k >= 3 {
                stage2_k3_pairs.push(pair.clone());
            }
            stage2_all_pairs.push(pair);
        }
    }

    let stage1_vs_native = session_cluster_bootstrap(&stage1_pairs, 2_000, 42);
    let stage2_vs_stage1_all = session_cluster_bootstrap(&stage2_all_pairs, 2_000, 42);
    let stage2_vs_stage1_k3 = session_cluster_bootstrap(&stage2_k3_pairs, 2_000, 42);

    let stage1_identifier_acc_pct = if stage1_id_scores.is_empty() {
        0.0
    } else {
        (stage1_id_scores.iter().sum::<f64>() / stage1_id_scores.len() as f64) * 100.0
    };
    let trail_diff_pp = if stage1_trail.is_empty() || stage2_trail.is_empty() {
        0.0
    } else {
        let m1 = stage1_trail.iter().sum::<f64>() / stage1_trail.len() as f64;
        let m2 = stage2_trail.iter().sum::<f64>() / stage2_trail.len() as f64;
        (m2 - m1) * 100.0
    };
    let cost_ratio = if stage1_cost > 0.0 {
        stage2_cost / stage1_cost
    } else {
        1.0
    };

    let stage1_decision = gates.evaluate_stage1(stage1_vs_native.diff_pp, stage1_identifier_acc_pct);
    let stage2_decision = gates.evaluate_stage2(
        stage2_vs_stage1_k3.diff_pp,
        stage2_vs_stage1_k3.ci95_low_pp,
        trail_diff_pp,
        cost_ratio,
    );

    EvalRunReport {
        harness: Some(harness),
        model,
        gates,
        records,
        stage1_vs_native,
        stage2_vs_stage1_all,
        stage2_vs_stage1_k3,
        stage1_identifier_acc_pct,
        stage1_decision,
        stage2_decision,
    }
}

pub fn default_ctxctl_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("ctxctl");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("ctxctl")
}

#[cfg(test)]
mod tests {
    use ctxctl_domain::{EventSeq, SessionKey};

    use super::*;
    use crate::corpus::Split;

    fn sample_window_and_probe() -> (ReplayWindow, EvalProbe) {
        let probe = EvalProbe {
            probe_id: "claude:sess-1#k3:id:1".into(),
            session_id: "claude:sess-1".into(),
            category: ProbeCategory::ExactIdentifier,
            compaction_k: 3,
            origin_window: 1,
            source_seq: EventSeq(12),
            question: "Which ticket was referenced?".into(),
            expected_tokens: vec!["PROJ-123".into(), "src/lib.rs".into()],
        };
        let window = ReplayWindow {
            window_id: "claude:sess-1#k3".into(),
            session_id: "claude:sess-1".into(),
            session_key: SessionKey::Claude {
                session_id: "sess-1".into(),
                agent_id: None,
            },
            harness: Harness::Claude,
            split: Split::Dev,
            project_lineage: "repo:demo".into(),
            transcript_path: PathBuf::from("/work/transcript.jsonl"),
            compaction_k: 3,
            cutoff_seq: EventSeq(42),
            native_summary: "Native summary text".into(),
            domain_checkpoint: "Domain checkpoint text".into(),
            stage1_injection: "Stage 1 injection text".into(),
            probes: vec![probe.clone()],
        };
        (window, probe)
    }

    #[test]
    fn parses_claude_json_answer_and_cost() {
        let sample = r#"{"type":"result","result":"PROJ-123 in src/lib.rs","total_cost_usd":0.042}"#;
        let (ans, cost) = parse_claude_json(sample);
        assert_eq!(ans, "PROJ-123 in src/lib.rs");
        assert!((cost - 0.042).abs() < 1e-9, "unexpected cost: {cost}");

        let (plain_ans, plain_cost) = parse_claude_json("plain text fallback");
        assert_eq!(plain_ans, "plain text fallback");
        assert!((plain_cost - 0.0).abs() < 1e-9);
    }

    #[test]
    fn parses_codex_exec_jsonl_answer_and_cost() {
        let sample = concat!(
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Checking archive...","phase":"commentary"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_4","type":"agent_message","text":"RXAI-488 in src/foo.rs","phase":"final_answer"}}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":100000,"cached_input_tokens":80000,"output_tokens":500}}"#,
            "\n"
        );
        let (ans, cost) = parse_codex_exec_jsonl(sample, "gpt-6.2-sol");
        assert_eq!(ans, "RXAI-488 in src/foo.rs");
        // uncached 20k * $2/M = $0.04 + cached 80k * $0.10/M = $0.008 + 500 * $10/M = $0.005 -> $0.053
        assert!((cost - 0.053).abs() < 1e-6, "unexpected cost: {cost}");
    }

    #[test]
    fn parses_agy_json_answer_and_cost() {
        let sample = r#"{"status":"SUCCESS","response":"src/bar.rs","usage":{"input_tokens":10000,"cache_read_tokens":40000,"output_tokens":1000}}"#;
        let (ans, cost) = parse_agy_json(sample, "gemini-4-neon-medium");
        assert_eq!(ans, "src/bar.rs");
        // uncached 10k * $3/M = $0.030 + cached 40k * $0.15/M = $0.006 + 1k * $15/M = $0.015 -> $0.051
        assert!((cost - 0.051).abs() < 1e-6, "unexpected cost: {cost}");
    }

    #[test]
    fn a_probe_reads_the_archive_only_up_to_the_cutoff_and_only_when_its_arm_allows_lookup() {
        let (window, probe) = sample_window_and_probe();
        for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
            for arm in [
                EvalArm::NativeCompact,
                EvalArm::NativePlusLookup,
                EvalArm::ClearNoLookup,
                EvalArm::ClearPlusLookup,
            ] {
                let bin = Path::new("/opt/bin/ctxctl");
                let prepared = prepare_probe(harness, bin, Path::new("/eval"), "model", &window, &probe, arm).unwrap();
                let given = everything_given_to(&prepared);
                assert_eq!(
                    given.contains("/opt/bin/ctxctl"),
                    arm.uses_lookup(),
                    "{harness:?} {arm:?}"
                );
                assert_eq!(
                    given.contains(r#""--eval-cutoff","42""#),
                    arm.uses_lookup(),
                    "{harness:?} {arm:?}"
                );
            }
        }
    }

    /// The command line and the scratch files, where each harness is told which MCP servers to start.
    fn everything_given_to(prepared: &PreparedProbe) -> String {
        let mut given: String = prepared.command.get_args().map(|arg| arg.to_string_lossy()).collect();
        let mut dirs = vec![prepared._scratch.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    given.push_str(&fs::read_to_string(path).unwrap());
                }
            }
        }
        given
    }

    #[test]
    fn shared_runner_scores_records_and_reports_errors_for_all_harnesses() {
        let (window, probe) = sample_window_and_probe();
        let long_tail = "x".repeat(300);

        let claude_out = json!({
            "result": format!("PROJ-123 and src/lib.rs {long_tail}"),
            "total_cost_usd": 0.015
        })
        .to_string();
        let codex_out = concat!(
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"PROJ-123 only","phase":"final_answer"}}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":100000,"cached_input_tokens":80000,"output_tokens":500}}"#,
            "\n"
        )
        .to_string();
        let agy_out = r#"{"status":"SUCCESS","response":"proj-123 and src/lib.rs","usage":{"input_tokens":10000,"cache_read_tokens":40000,"output_tokens":1000}}"#.to_string();

        let cases = [
            (Harness::Claude, "opus", claude_out, 1.0, 0.015, 240usize),
            (Harness::Codex, "gpt-6.2-sol", codex_out, 0.5, 0.053, 13usize),
            (Harness::Agy, "gemini-4-neon-medium", agy_out, 0.75, 0.051, 23usize),
        ];

        for (harness, model, payload, expected_score, expected_cost, expected_preview_len) in cases {
            let scratch = TempDir::new().unwrap();
            let scratch_path = scratch.path().to_path_buf();
            let mut command = Command::new("sh");
            command.args(["-c", "printf '%s' \"$1\"", "sh", &payload]);
            let prepared = PreparedProbe {
                command,
                _scratch: scratch,
            };

            let rec = run_prepared_probe(harness, prepared, model, &window, &probe, EvalArm::NativePlusLookup)
                .expect("fake probe command should succeed");
            assert!(!scratch_path.exists(), "scratch dir should be removed after run");
            assert_eq!(rec.window_id, window.window_id);
            assert_eq!(rec.session_id, window.session_id);
            assert_eq!(rec.probe_id, probe.probe_id);
            assert_eq!(rec.category, probe.category);
            assert_eq!(rec.compaction_k, window.compaction_k);
            assert_eq!(rec.arm, EvalArm::NativePlusLookup);
            assert!((rec.score - expected_score).abs() < 1e-9);
            assert!((rec.cost_usd - expected_cost).abs() < 1e-6);
            assert_eq!(rec.answer_preview.chars().count(), expected_preview_len);
        }

        // Non-zero exit includes harness label and stderr, and cleans up scratch.
        let scratch = TempDir::new().unwrap();
        let scratch_path = scratch.path().to_path_buf();
        let mut failing = Command::new("sh");
        failing.args(["-c", "echo 'boom' >&2; exit 7"]);
        let err = run_prepared_probe(
            Harness::Codex,
            PreparedProbe {
                command: failing,
                _scratch: scratch,
            },
            "gpt-6.2-sol",
            &window,
            &probe,
            EvalArm::NativeCompact,
        )
        .unwrap_err();
        assert!(err.starts_with("codex exited "), "unexpected error: {err}");
        assert!(err.ends_with(": boom"), "unexpected error: {err}");
        assert!(!scratch_path.exists());

        // Launch failure includes harness label and cleans up scratch.
        let scratch = TempDir::new().unwrap();
        let scratch_path = scratch.path().to_path_buf();
        let missing_bin = scratch_path.join("no-such-harness-binary");
        let err = run_prepared_probe(
            Harness::Claude,
            PreparedProbe {
                command: Command::new(missing_bin),
                _scratch: scratch,
            },
            "opus",
            &window,
            &probe,
            EvalArm::NativeCompact,
        )
        .unwrap_err();
        assert!(err.starts_with("failed to launch claude: "), "unexpected error: {err}");
        assert!(!scratch_path.exists());
    }
}
