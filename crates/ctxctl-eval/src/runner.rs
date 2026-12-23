use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use ctxctl_domain::{EvalGates, GateDecision, Harness, ModelCatalog, UsageSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::bootstrap::{BootstrapResult, PairedObservation, session_cluster_bootstrap};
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
    match harness {
        Harness::Claude => execute_probe_claude(ctxctl_bin, eval_state_dir, model, window, probe, arm),
        Harness::Codex => execute_probe_codex(ctxctl_bin, eval_state_dir, model, window, probe, arm),
        Harness::Agy => execute_probe_agy(ctxctl_bin, eval_state_dir, model, window, probe, arm),
    }
}

/// Execute one isolated single-probe turn via `claude -p` (with real cutoff-locked `ctxctl mcp` on lookup arms).
pub fn execute_probe_claude(
    ctxctl_bin: &Path,
    eval_state_dir: &Path,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<ProbeRunRecord, String> {
    let prompt = build_prompt(
        window,
        probe,
        arm,
        "You have read-only archive tools (`mcp__ctxctl__context_search`, `mcp__ctxctl__context_read`, `mcp__ctxctl__context_inspect`) scoped to this session before compaction. Use them whenever the summary omits exact paths, IDs, or details.",
    );

    let mut cmd = Command::new("claude");
    cmd.args([
        "-p",
        "--model",
        model,
        "--output-format",
        "json",
        "--no-session-persistence",
        "--dangerously-skip-permissions",
        "--strict-mcp-config",
    ]);

    // Write isolated temp MCP config (empty for non-lookup arms, cutoff-locked ctxctl mcp for lookup arms).
    let tmp_cfg = eval_state_dir.join(format!(
        "mcp-{}-{}.json",
        arm.as_str(),
        probe.probe_id.replace([':', '/', '#'], "_")
    ));
    let mcp_json = if arm.uses_lookup() {
        json!({
            "mcpServers": {
                "ctxctl": {
                    "command": ctxctl_bin,
                    "args": [
                        "mcp",
                        "--eval-session", &window.session_id,
                        "--eval-transcript", &window.transcript_path,
                        "--eval-cutoff", window.cutoff_seq.0.to_string()
                    ],
                    "alwaysLoad": true,
                    "env": {
                        "CTXCTL_STATE_DIR": eval_state_dir
                    }
                }
            }
        })
    } else {
        json!({ "mcpServers": {} })
    };
    fs::write(&tmp_cfg, serde_json::to_string(&mcp_json).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    cmd.arg("--mcp-config").arg(&tmp_cfg);
    // Disable all built-in filesystem/shell tools so the model can NEVER peek at live repo files on disk.
    cmd.args(["--tools", ""]);
    if arm.uses_lookup() {
        cmd.args([
            "--allowed-tools",
            "mcp__ctxctl__context_inspect,mcp__ctxctl__context_search,mcp__ctxctl__context_read",
        ]);
    }
    cmd.arg("--").arg(&prompt);

    let out = cmd.output().map_err(|e| format!("failed to launch claude: {e}"))?;
    if let Err(err) = fs::remove_file(&tmp_cfg) {
        eprintln!("  [warn] could not remove {}: {err}", tmp_cfg.display());
    }
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("claude exited {}: {}", out.status, stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| json!({ "result": stdout.to_string() }));
    let answer = parsed.get("result").and_then(Value::as_str).unwrap_or("").to_string();
    let cost_usd = parsed.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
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

/// Execute one isolated single-probe turn via `codex exec` (with shell/plugins/apps disabled and
/// cutoff-locked `ctxctl mcp` attached only on lookup arms).
pub fn execute_probe_codex(
    ctxctl_bin: &Path,
    eval_state_dir: &Path,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<ProbeRunRecord, String> {
    let prompt = build_prompt(
        window,
        probe,
        arm,
        "You have read-only archive tools from the `ctxctl` MCP server (`context_search`, `context_read`, `context_inspect`) scoped to this session before compaction. Use them whenever the summary omits exact paths, IDs, or details.",
    );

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
        model,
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

    if arm.uses_lookup() {
        let bin_toml = serde_json::to_string(&ctxctl_bin.to_string_lossy()).map_err(|e| e.to_string())?;
        let mcp_args = vec![
            "mcp".to_string(),
            "--eval-session".to_string(),
            window.session_id.clone(),
            "--eval-transcript".to_string(),
            window.transcript_path.to_string_lossy().into_owned(),
            "--eval-cutoff".to_string(),
            window.cutoff_seq.0.to_string(),
        ];
        let args_toml = serde_json::to_string(&mcp_args).map_err(|e| e.to_string())?;
        let state_toml = serde_json::to_string(&eval_state_dir.to_string_lossy()).map_err(|e| e.to_string())?;
        cmd.args([
            "-c",
            &format!("mcp_servers.ctxctl.command={bin_toml}"),
            "-c",
            &format!("mcp_servers.ctxctl.args={args_toml}"),
            "-c",
            &format!("mcp_servers.ctxctl.env.CTXCTL_STATE_DIR={state_toml}"),
        ]);
    }
    cmd.arg(&prompt);

    let out = cmd.output().map_err(|e| format!("failed to launch codex: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("codex exited {}: {}", out.status, stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (answer, cost_usd) = parse_codex_exec_jsonl(&stdout, model);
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

/// Execute one isolated single-probe turn via `agy -p` with a workspace-local `PreToolUse` sandbox hook
/// that blocks all tools on baseline arms and permits only the cutoff-locked `ctxctl-eval_archive` MCP
/// server on lookup arms.
pub fn execute_probe_agy(
    ctxctl_bin: &Path,
    eval_state_dir: &Path,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<ProbeRunRecord, String> {
    let prompt = build_prompt(
        window,
        probe,
        arm,
        "You have read-only archive tools from the `ctxctl-eval_archive` MCP server (`context_search`, `context_read`, `context_inspect`) scoped to this session before compaction. Call them via `call_mcp_tool` with `ServerName: \"ctxctl-eval_archive\"` whenever the summary omits exact paths, IDs, or details. Do not call `ctxctl_ctxctl` or any filesystem/shell tools.",
    );

    let tmp_dir = TempDir::new().map_err(|e| e.to_string())?;
    let plugin_dir = tmp_dir.path().join(".agents").join("plugins").join("ctxctl-eval");
    fs::create_dir_all(&plugin_dir).map_err(|e| e.to_string())?;
    fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::to_string(&json!({ "name": "ctxctl-eval" })).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;

    if arm.uses_lookup() {
        let mcp_cfg = json!({
            "mcpServers": {
                "archive": {
                    "command": ctxctl_bin,
                    "args": [
                        "mcp",
                        "--eval-session", &window.session_id,
                        "--eval-transcript", &window.transcript_path,
                        "--eval-cutoff", window.cutoff_seq.0.to_string()
                    ],
                    "env": {
                        "CTXCTL_STATE_DIR": eval_state_dir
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

    let guard_script = if arm.uses_lookup() {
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
        model,
        "--output-format",
        "json",
        "--disable-slash-commands",
        "--dangerously-skip-permissions",
        "-p",
        &prompt,
    ]);

    let out = cmd.output().map_err(|e| format!("failed to launch agy: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("agy exited {}: {}", out.status, stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (answer, cost_usd) = parse_agy_json(&stdout, model);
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
    use super::*;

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
}
