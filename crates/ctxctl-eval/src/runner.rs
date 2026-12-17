use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use ctxctl_domain::{EvalGates, GateDecision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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

/// Execute one isolated single-probe turn via `claude -p` (with real cutoff-locked `ctxctl mcp` on lookup arms).
pub fn execute_probe_claude(
    ctxctl_bin: &Path,
    eval_state_dir: &Path,
    model: &str,
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
) -> Result<ProbeRunRecord, String> {
    let context_body = match arm {
        EvalArm::NativeCompact => window.native_summary.clone(),
        EvalArm::NativePlusLookup => format!("{}\n\n{}", window.native_summary, window.stage1_injection),
        EvalArm::ClearNoLookup | EvalArm::ClearPlusLookup => window.domain_checkpoint.clone(),
    };

    let lookup_hint = if arm.uses_lookup() {
        "You have read-only archive tools (`mcp__ctxctl__context_search`, `mcp__ctxctl__context_read`, `mcp__ctxctl__context_inspect`) scoped to this session before compaction. Use them whenever the summary omits exact paths, IDs, or details."
    } else {
        "Answer solely from the compacted context below. Do not run shell commands or inspect files."
    };

    let prompt = format!(
        "You are continuing a compacted coding session. {lookup_hint}\n\n\
         <compacted-context>\n{context_body}\n</compacted-context>\n\n\
         Question: {}\n\
         Answer concisely and quote exact file paths, keys, and identifiers verbatim.",
        probe.question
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
    let _ = fs::remove_file(&tmp_cfg);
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

pub fn aggregate_report(model: String, records: Vec<ProbeRunRecord>) -> EvalRunReport {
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
