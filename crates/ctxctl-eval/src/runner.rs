use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use ctxctl_app::{AppConfig, InspectRequest, PinnedSession};
use ctxctl_domain::{Harness, InspectDetail, ModelCatalog, ReadCutoff, UsageSnapshot};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::backend::{open_app, with_causes};
use crate::bootstrap::{BootstrapResult, PairedObservation, session_cluster_bootstrap};
use crate::gates::{EvalGates, GateDecision};
use crate::made_by::MadeBy;
use crate::probes::{EvalProbe, ProbeCategory, ReplayWindow, score_answer_deterministic};

/// The aliases are what older results files say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvalArm {
    NativeCompact,
    #[serde(rename = "native+lookup", alias = "native-plus-lookup")]
    NativePlusLookup,
    ClearNoLookup,
    #[serde(rename = "clear+lookup", alias = "clear-plus-lookup")]
    ClearPlusLookup,
}

impl EvalArm {
    pub const ALL: [EvalArm; 4] = [
        EvalArm::NativeCompact,
        EvalArm::NativePlusLookup,
        EvalArm::ClearNoLookup,
        EvalArm::ClearPlusLookup,
    ];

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

/// What became of one probe in one arm.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeRunRecord {
    pub window_id: String,
    pub session_id: String,
    pub probe_id: String,
    pub category: ProbeCategory,
    pub compaction_k: u32,
    pub arm: EvalArm,
    #[serde(flatten)]
    pub outcome: ProbeOutcome,
}

impl ProbeRunRecord {
    fn new(window: &ReplayWindow, probe: &EvalProbe, arm: EvalArm, outcome: ProbeOutcome) -> Self {
        Self {
            window_id: window.window_id.clone(),
            session_id: window.session_id.clone(),
            probe_id: probe.probe_id.clone(),
            category: probe.category,
            compaction_k: window.compaction_k,
            arm,
            outcome,
        }
    }
}

/// Untagged, so that an older results file, which holds only scores, can still be read.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProbeOutcome {
    Scored(ScoredProbe),
    Failed { failure: ProbeFailure },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoredProbe {
    pub score: f64,
    /// `None` if the harness didn't report it, or the model's price is unknown.
    #[serde(default, deserialize_with = "saved_cost")]
    pub cost_usd: Option<f64>,
    pub answer_preview: String,
}

/// Why a probe has no score.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ProbeFailure {
    /// The session's checkpoint didn't fit, so a `clear-*` arm has nothing to give the model.
    NoCheckpoint,
    NotPrepared {
        error: String,
    },
    NotLaunched {
        error: String,
    },
    Exited {
        status: String,
        stderr: String,
    },
    /// The harness exited normally, but its output says that the run failed.
    ReportedError {
        message: String,
    },
    /// The output isn't in the harness's format, or holds no answer.
    UnreadableOutput {
        error: String,
        stdout_preview: String,
    },
}

impl ProbeFailure {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProbeFailure::NoCheckpoint => "no checkpoint",
            ProbeFailure::NotPrepared { .. } => "not prepared",
            ProbeFailure::NotLaunched { .. } => "not launched",
            ProbeFailure::Exited { .. } => "exited with an error",
            ProbeFailure::ReportedError { .. } => "reported an error",
            ProbeFailure::UnreadableOutput { .. } => "unreadable output",
        }
    }

    fn unreadable(error: impl Display, stdout: &str) -> Self {
        ProbeFailure::UnreadableOutput {
            error: error.to_string(),
            stdout_preview: preview(stdout),
        }
    }
}

/// A probe that reached a model is never free, so a cost of zero is one that nobody worked out.
fn known_cost(cost_usd: f64) -> Option<f64> {
    (cost_usd > 0.0).then_some(cost_usd)
}

fn saved_cost<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Ok(Option::<f64>::deserialize(deserializer)?.and_then(known_cost))
}

fn preview(text: &str) -> String {
    text.chars().take(240).collect()
}

/// The part of a results file that is read back. Every other figure in it is worked out from this.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalRun {
    #[serde(default)]
    pub harness: Option<Harness>,
    /// What made the windows of each harness's sessions. `None` in a file saved before runs recorded it.
    #[serde(default)]
    pub made_by: Option<BTreeMap<Harness, MadeBy>>,
    pub model: String,
    pub gates: EvalGates,
    pub records: Vec<ProbeRunRecord>,
}

/// `None` is a figure that no probe gave, or one that depends on an unknown cost.
#[derive(Clone, Debug, Serialize)]
pub struct EvalRunReport {
    #[serde(flatten)]
    pub run: EvalRun,
    pub arms: Vec<ArmSummary>,
    pub stage1_vs_native: Option<BootstrapResult>,
    pub stage2_vs_stage1_all: Option<BootstrapResult>,
    pub stage2_vs_stage1_k3: Option<BootstrapResult>,
    pub stage1_identifier_acc_pct: Option<f64>,
    pub stage2_trail_diff_pp: Option<f64>,
    pub stage2_cost_ratio: Option<f64>,
    pub stage1_decision: GateDecision,
    pub stage2_decision: GateDecision,
}

/// One arm on its own, over the probes that it scored. With failures, two arms' figures can cover
/// different probes; the stages compare only pairs.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ArmSummary {
    pub arm: EvalArm,
    pub scored: usize,
    pub failed: BTreeMap<&'static str, usize>,
    /// Probes that only other arms have a record of.
    pub not_recorded: usize,
    pub mean_pct: Option<f64>,
    pub trail_pct: Option<f64>,
    pub identifier_pct: Option<f64>,
    pub human_ask_pct: Option<f64>,
    pub total_cost_usd: Option<f64>,
}

fn build_prompt(
    window: &ReplayWindow,
    probe: &EvalProbe,
    arm: EvalArm,
    lookup_hint: &str,
) -> Result<String, ProbeFailure> {
    let context_body = match arm {
        EvalArm::NativeCompact => window.native_summary.clone(),
        EvalArm::NativePlusLookup => format!("{}\n\n{}", window.native_summary, window.stage1_injection),
        EvalArm::ClearNoLookup | EvalArm::ClearPlusLookup => {
            window.domain_checkpoint.clone().ok_or(ProbeFailure::NoCheckpoint)?
        }
    };
    let hint = if arm.uses_lookup() {
        lookup_hint
    } else {
        "Answer solely from the compacted context below. Do not run shell commands or inspect files."
    };
    Ok(format!(
        "You are continuing a compacted coding session. {hint}\n\n\
         <compacted-context>\n{context_body}\n</compacted-context>\n\n\
         Question: {}\n\
         Answer concisely and quote exact file paths, keys, and identifiers verbatim.",
        probe.question
    ))
}

struct ProbeCommandInput<'a> {
    ctxctl_bin: &'a Path,
    eval_state_dir: &'a Path,
    model: &'a str,
    window: &'a ReplayWindow,
    arm: EvalArm,
    prompt: &'a str,
}

#[derive(Debug)]
struct PreparedProbe {
    command: Command,
    /// Keeps per-probe scratch files alive until the child process exits.
    _scratch: TempDir,
}

#[derive(Debug)]
struct HarnessAnswer {
    text: String,
    cost_usd: Option<f64>,
}

trait ProbeDriver {
    fn lookup_hint(&self) -> &'static str;
    fn build_command(&self, input: &ProbeCommandInput<'_>) -> Result<PreparedProbe, String>;
    fn parse_output(&self, stdout: &str, model: &str) -> Result<HarnessAnswer, ProbeFailure>;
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
) -> Result<PreparedProbe, ProbeFailure> {
    let driver = probe_driver(harness);
    let prompt = build_prompt(window, probe, arm, driver.lookup_hint())?;
    driver
        .build_command(&ProbeCommandInput {
            ctxctl_bin,
            eval_state_dir,
            model,
            window,
            arm,
            prompt: &prompt,
        })
        .map_err(|error| ProbeFailure::NotPrepared { error })
}

fn run_prepared_probe(
    harness: Harness,
    mut prepared: PreparedProbe,
    model: &str,
    probe: &EvalProbe,
) -> Result<ScoredProbe, ProbeFailure> {
    let out = prepared
        .command
        .output()
        .map_err(|e| ProbeFailure::NotLaunched { error: e.to_string() })?;
    if !out.status.success() {
        return Err(ProbeFailure::Exited {
            status: out.status.to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    let answer = probe_driver(harness).parse_output(&String::from_utf8_lossy(&out.stdout), model)?;
    Ok(ScoredProbe {
        score: score_answer_deterministic(probe, &answer.text),
        cost_usd: answer.cost_usd,
        answer_preview: preview(&answer.text),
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
) -> ProbeRunRecord {
    let outcome = match prepare_probe(harness, ctxctl_bin, eval_state_dir, model, window, probe, arm)
        .and_then(|prepared| run_prepared_probe(harness, prepared, model, probe))
    {
        Ok(scored) => ProbeOutcome::Scored(scored),
        Err(failure) => ProbeOutcome::Failed { failure },
    };
    ProbeRunRecord::new(window, probe, arm, outcome)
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

    fn parse_output(&self, stdout: &str, _model: &str) -> Result<HarnessAnswer, ProbeFailure> {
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

    fn parse_output(&self, stdout: &str, model: &str) -> Result<HarnessAnswer, ProbeFailure> {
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

    fn parse_output(&self, stdout: &str, model: &str) -> Result<HarnessAnswer, ProbeFailure> {
        parse_agy_json(stdout, model)
    }
}

fn parse_claude_json(stdout: &str) -> Result<HarnessAnswer, ProbeFailure> {
    let parsed: Value = serde_json::from_str(stdout).map_err(|e| ProbeFailure::unreadable(e, stdout))?;
    if parsed.get("is_error").and_then(Value::as_bool) == Some(true) {
        return Err(ProbeFailure::ReportedError {
            message: preview(stdout),
        });
    }
    Ok(HarnessAnswer {
        text: string_field(&parsed, "result").ok_or_else(|| ProbeFailure::unreadable("no answer", stdout))?,
        cost_usd: parsed
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .and_then(known_cost),
    })
}

fn parse_codex_exec_jsonl(stdout: &str, model: &str) -> Result<HarnessAnswer, ProbeFailure> {
    let mut final_answer: Option<String> = None;
    let mut last_message: Option<String> = None;
    let mut turns: Vec<Option<UsageSnapshot>> = Vec::new();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("item.completed") => {
                if let Some(item) = v.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("agent_message")
                    && let Some(text) = string_field(item, "text")
                {
                    if item.get("phase").and_then(Value::as_str) == Some("final_answer") {
                        final_answer = Some(text.clone());
                    }
                    last_message = Some(text);
                }
            }
            Some("turn.completed") => {
                turns.push(reported_usage(
                    &v,
                    ["input_tokens", "cached_input_tokens", "output_tokens"],
                    UsageSnapshot::from_codex,
                ));
            }
            Some("turn.failed") => return Err(ProbeFailure::ReportedError { message: preview(line) }),
            _ => {}
        }
    }
    let usage = turns.into_iter().collect::<Option<Vec<_>>>().map(|turns| {
        turns.into_iter().fold(UsageSnapshot::default(), |mut total, turn| {
            total.add_cumulative(turn);
            total
        })
    });
    Ok(HarnessAnswer {
        text: final_answer
            .or(last_message)
            .ok_or_else(|| ProbeFailure::unreadable("no answer", stdout))?,
        cost_usd: modeled_cost(model, usage),
    })
}

fn parse_agy_json(stdout: &str, model: &str) -> Result<HarnessAnswer, ProbeFailure> {
    let parsed: Value = serde_json::from_str(stdout).map_err(|e| ProbeFailure::unreadable(e, stdout))?;
    if string_field(&parsed, "status").is_some_and(|status| status != "SUCCESS") {
        return Err(ProbeFailure::ReportedError {
            message: preview(stdout),
        });
    }
    let usage = reported_usage(
        &parsed,
        ["input_tokens", "cache_read_tokens", "output_tokens"],
        UsageSnapshot::from_agy,
    );
    Ok(HarnessAnswer {
        text: string_field(&parsed, "response").ok_or_else(|| ProbeFailure::unreadable("no answer", stdout))?,
        cost_usd: modeled_cost(model, usage),
    })
}

fn string_field(value: &Value, field: &str) -> Option<String> {
    value.get(field).and_then(Value::as_str).map(str::to_string)
}

/// `None` unless all three counts are there. Codex and `agy` write a count of zero, so a missing one is
/// unknown.
fn reported_usage(
    row: &Value,
    [input, cached, output]: [&str; 3],
    normalize: fn(u64, u64, u64) -> UsageSnapshot,
) -> Option<UsageSnapshot> {
    let usage = row.get("usage")?;
    let tokens = |field: &str| usage.get(field).and_then(Value::as_u64);
    Some(normalize(tokens(input)?, tokens(cached)?, tokens(output)?))
}

fn modeled_cost(model: &str, usage: Option<UsageSnapshot>) -> Option<f64> {
    known_cost(ModelCatalog.lookup(model)?.estimate_cost_usd(usage?))
}

/// A probe that both arms of a comparison scored.
struct ScoredPair<'a> {
    record: &'a ProbeRunRecord,
    baseline: &'a ScoredProbe,
    treatment: &'a ScoredProbe,
}

/// The only source of a stage's figures, so that its scores, costs and intervals all cover the same
/// probes.
fn scored_pairs(records: &[ProbeRunRecord], baseline: EvalArm, treatment: EvalArm) -> Vec<ScoredPair<'_>> {
    let baseline = scored_in(records, baseline);
    let treatment = scored_in(records, treatment);
    baseline
        .into_iter()
        .filter_map(|(probe_id, (record, baseline))| {
            let (_, treatment) = treatment.get(probe_id)?;
            Some(ScoredPair {
                record,
                baseline,
                treatment,
            })
        })
        .collect()
}

fn scored_in(records: &[ProbeRunRecord], arm: EvalArm) -> BTreeMap<&str, (&ProbeRunRecord, &ScoredProbe)> {
    records
        .iter()
        .filter(|record| record.arm == arm)
        .filter_map(|record| match &record.outcome {
            ProbeOutcome::Scored(scored) => Some((record.probe_id.as_str(), (record, scored))),
            ProbeOutcome::Failed { .. } => None,
        })
        .collect()
}

fn compare<'a>(pairs: impl Iterator<Item = &'a ScoredPair<'a>>) -> Option<BootstrapResult> {
    let observations: Vec<PairedObservation> = pairs
        .map(|pair| PairedObservation {
            session_id: pair.record.session_id.clone(),
            probe_id: pair.record.probe_id.clone(),
            baseline_score: pair.baseline.score,
            treatment_score: pair.treatment.score,
        })
        .collect();
    session_cluster_bootstrap(&observations, 2_000, 42)
}

fn mean(scores: impl Iterator<Item = f64>) -> Option<f64> {
    let scores: Vec<f64> = scores.collect();
    (!scores.is_empty()).then(|| scores.iter().sum::<f64>() / scores.len() as f64)
}

fn total_cost<'a>(probes: impl Iterator<Item = &'a ScoredProbe>) -> Option<f64> {
    let costs = probes.map(|probe| probe.cost_usd).collect::<Option<Vec<f64>>>()?;
    (!costs.is_empty()).then(|| costs.iter().sum())
}

fn summarize_arm(records: &[ProbeRunRecord], arm: EvalArm) -> ArmSummary {
    let scored = scored_in(records, arm);
    let mut failed = BTreeMap::new();
    for record in records.iter().filter(|record| record.arm == arm) {
        if let ProbeOutcome::Failed { failure } = &record.outcome {
            let count: &mut usize = failed.entry(failure.as_str()).or_default();
            *count = count.saturating_add(1);
        }
    }
    let probes: BTreeSet<&str> = records.iter().map(|record| record.probe_id.as_str()).collect();
    let recorded: BTreeSet<&str> = records
        .iter()
        .filter(|record| record.arm == arm)
        .map(|record| record.probe_id.as_str())
        .collect();
    let mean_pct = |category: Option<ProbeCategory>| {
        mean(
            scored
                .values()
                .filter(|(record, _)| category.is_none_or(|c| record.category == c))
                .map(|(_, probe)| probe.score),
        )
        .map(|score| score * 100.0)
    };
    ArmSummary {
        arm,
        scored: scored.len(),
        failed,
        not_recorded: probes.difference(&recorded).count(),
        mean_pct: mean_pct(None),
        trail_pct: mean_pct(Some(ProbeCategory::ArtifactTrail)),
        identifier_pct: mean_pct(Some(ProbeCategory::ExactIdentifier)),
        human_ask_pct: mean_pct(Some(ProbeCategory::HumanAsk)),
        total_cost_usd: total_cost(scored.values().map(|(_, probe)| *probe)),
    }
}

pub fn aggregate_report(run: EvalRun) -> EvalRunReport {
    let stage1 = scored_pairs(&run.records, EvalArm::NativeCompact, EvalArm::NativePlusLookup);
    let stage2 = scored_pairs(&run.records, EvalArm::NativePlusLookup, EvalArm::ClearPlusLookup);

    let stage1_vs_native = compare(stage1.iter());
    let stage1_identifier_acc_pct = mean(
        stage1
            .iter()
            .filter(|pair| pair.record.category == ProbeCategory::ExactIdentifier)
            .map(|pair| pair.treatment.score),
    )
    .map(|score| score * 100.0);

    let stage2_vs_stage1_all = compare(stage2.iter());
    let stage2_vs_stage1_k3 = compare(stage2.iter().filter(|pair| pair.record.compaction_k >= 3));
    let trail = || {
        stage2
            .iter()
            .filter(|pair| pair.record.category == ProbeCategory::ArtifactTrail)
    };
    let stage2_trail_diff_pp = mean(trail().map(|pair| pair.treatment.score))
        .zip(mean(trail().map(|pair| pair.baseline.score)))
        .map(|(treatment, baseline)| (treatment - baseline) * 100.0);
    let stage2_cost_ratio = total_cost(stage2.iter().map(|pair| pair.treatment))
        .zip(total_cost(stage2.iter().map(|pair| pair.baseline)))
        .map(|(treatment, baseline)| treatment / baseline);

    let stage1_decision = run
        .gates
        .evaluate_stage1(stage1_vs_native.map(|result| result.diff_pp), stage1_identifier_acc_pct);
    let stage2_decision = run
        .gates
        .evaluate_stage2(stage2_vs_stage1_k3, stage2_trail_diff_pp, stage2_cost_ratio);

    EvalRunReport {
        arms: EvalArm::ALL.map(|arm| summarize_arm(&run.records, arm)).to_vec(),
        run,
        stage1_vs_native,
        stage2_vs_stage1_all,
        stage2_vs_stage1_k3,
        stage1_identifier_acc_pct,
        stage2_trail_diff_pp,
        stage2_cost_ratio,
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

/// Refuses a `ctxctl` that isn't the build this eval is. Starts it as a probe does, on an empty transcript
/// of the window's harness, and compares the archive it makes with this build's: an archive's name has the
/// versions of its schema, parser and redactor, which can change while ctxctl's own stays the same.
pub fn check_ctxctl(ctxctl_bin: &Path, window: &ReplayWindow) -> Result<(), String> {
    let (version, archive) = answer_of(ctxctl_bin, window).map_err(|e| format!("{}: {e}", ctxctl_bin.display()))?;
    let ours = &window.made_by.ctxctl;
    let our_archive = archive_of_this_build(window)?;
    let problem = if version != *ours {
        format!("is ctxctl {version}, not {ours}")
    } else if archive != our_archive {
        format!(
            "has another version of the schema, parser or redactor: it names a {} archive {archive}, not {our_archive}",
            window.harness.as_str()
        )
    } else {
        return Ok(());
    };
    Err(format!(
        "{} {problem}. Build ctxctl and ctxctl-eval from the same checkout, or name another with --ctxctl-bin",
        ctxctl_bin.display()
    ))
}

/// The version that a `ctxctl` reports, and the name of the archive that it makes.
fn answer_of(ctxctl_bin: &Path, window: &ReplayWindow) -> Result<(String, String), String> {
    let scratch = TempDir::new().map_err(|e| e.to_string())?;
    let window = ReplayWindow {
        transcript_path: empty_transcript(scratch.path())?,
        ..window.clone()
    };
    let state_dir = scratch.path().join("state");
    let mut server = Command::new(ctxctl_bin)
        .args(eval_mcp_args(&window, window.harness))
        .env("CTXCTL_STATE_DIR", &state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let requests = format!(
        "{}\n{}\n",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "context_inspect"}}),
    );
    // A server that refuses its arguments exits without reading, and then its status and stderr say more.
    let sent = server
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(requests.as_bytes()));
    let out = server.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{}: {}", out.status, stderr.trim()));
    }
    sent.map_err(|e| e.to_string())?;
    let version = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|answer| string_field(answer.pointer("/result/serverInfo")?, "version"))
        .ok_or("it doesn't say its version")?;
    Ok((version, archive_in(&state_dir)?))
}

fn archive_of_this_build(window: &ReplayWindow) -> Result<String, String> {
    let scratch = TempDir::new().map_err(|e| e.to_string())?;
    let state_dir = scratch.path().join("state");
    let app = open_app(&AppConfig::rooted_at(scratch.path()), state_dir.clone())?;
    let pinned = PinnedSession {
        key: window.session_key.clone(),
        transcript_path: empty_transcript(scratch.path())?,
        cutoff: ReadCutoff::Live,
        reader: None,
    };
    let request = InspectRequest {
        detail: InspectDetail::Summary,
        limit: None,
    };
    app.inspect(pinned.bind(), request).map_err(|e| with_causes(&e))?;
    archive_in(&state_dir)
}

fn empty_transcript(dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join("transcript.jsonl");
    fs::write(&path, "").map_err(|e| e.to_string())?;
    Ok(path)
}

/// The name of the only archive in a state directory.
fn archive_in(state_dir: &Path) -> Result<String, String> {
    fs::read_dir(state_dir.join("sessions"))
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|file| file.file_name().to_string_lossy().into_owned())
        .find(|name| name.ends_with(".db"))
        .ok_or("it made no archive".into())
}

#[cfg(test)]
mod tests {
    use ctxctl_domain::{EventSeq, SessionKey};

    use super::*;
    use crate::corpus::Split;
    use crate::gates::InconclusiveReason;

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
        let window = saved_window(&probe, Some("Domain checkpoint text"));
        (window, probe)
    }

    /// A window as `extract` saves it.
    fn saved_window(probe: &EvalProbe, domain_checkpoint: Option<&str>) -> ReplayWindow {
        serde_json::from_value(json!({
            "window_id": "claude:sess-1#k3",
            "made_by": MadeBy::this_build(Harness::Claude),
            "session_id": "claude:sess-1",
            "session_key": SessionKey::Claude { session_id: "sess-1".into(), agent_id: None },
            "harness": Harness::Claude,
            "split": Split::Dev,
            "project_lineage": "repo:demo",
            "transcript_path": "/work/transcript.jsonl",
            "compaction_k": 3,
            "cutoff_seq": 42,
            "native_summary": "Native summary text",
            "domain_checkpoint": domain_checkpoint,
            "stage1_injection": "Stage 1 injection text",
            "probes": [probe],
        }))
        .unwrap()
    }

    #[test]
    fn parses_claude_json_answer_and_cost() {
        let sample = r#"{"type":"result","result":"PROJ-123 in src/lib.rs","total_cost_usd":0.042}"#;
        let answer = parse_claude_json(sample).unwrap();
        assert_eq!(answer.text, "PROJ-123 in src/lib.rs");
        assert_cost(answer.cost_usd, 0.042);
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
        let answer = parse_codex_exec_jsonl(sample, "gpt-6.2-sol").unwrap();
        assert_eq!(answer.text, "RXAI-488 in src/foo.rs");
        // uncached 20k * $2/M = $0.04 + cached 80k * $0.10/M = $0.008 + 500 * $10/M = $0.005 -> $0.053
        assert_cost(answer.cost_usd, 0.053);
    }

    #[test]
    fn parses_agy_json_answer_and_cost() {
        let sample = r#"{"status":"SUCCESS","response":"src/bar.rs","usage":{"input_tokens":10000,"cache_read_tokens":40000,"output_tokens":1000}}"#;
        let answer = parse_agy_json(sample, "gemini-4-neon-medium").unwrap();
        assert_eq!(answer.text, "src/bar.rs");
        // uncached 10k * $3/M = $0.030 + cached 40k * $0.15/M = $0.006 + 1k * $15/M = $0.015 -> $0.051
        assert_cost(answer.cost_usd, 0.051);
    }

    fn assert_cost(actual: Option<f64>, expected: f64) {
        assert!(
            actual.is_some_and(|cost| (cost - expected).abs() < 1e-6),
            "expected ${expected}, got {actual:?}"
        );
    }

    #[test]
    fn output_without_an_answer_is_a_failure_even_when_it_names_the_expected_tokens() {
        let (_, probe) = sample_window_and_probe();
        let run = |harness, stdout: &str| run_prepared_probe(harness, prints(stdout), "opus", &probe);
        for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
            for stdout in ["", "panicked at PROJ-123 src/lib.rs", r#"{"text":"PROJ-123"}"#] {
                let result = run(harness, stdout);
                assert!(
                    matches!(result, Err(ProbeFailure::UnreadableOutput { .. })),
                    "{harness:?} {stdout:?}: {result:?}"
                );
            }
        }
        for (harness, stdout) in [
            (Harness::Claude, r#"{"is_error":true,"result":"API Error on PROJ-123"}"#),
            (
                Harness::Codex,
                "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"PROJ-123\"}}\n{\"type\":\"turn.failed\",\"error\":{\"message\":\"overloaded\"}}",
            ),
            (Harness::Agy, r#"{"status":"ERROR","response":"PROJ-123"}"#),
        ] {
            let result = run(harness, stdout);
            assert!(
                matches!(result, Err(ProbeFailure::ReportedError { .. })),
                "{harness:?}: {result:?}"
            );
        }
    }

    #[test]
    fn a_cost_is_unknown_without_a_price_or_a_full_token_count() {
        let codex = |usage: Value| {
            format!(
                "{}\n{}",
                json!({"type": "item.completed", "item": {"type": "agent_message", "text": "a"}}),
                json!({"type": "turn.completed", "usage": usage})
            )
        };
        let full = json!({"input_tokens": 100, "cached_input_tokens": 0, "output_tokens": 5});
        let partial = json!({"input_tokens": 100, "output_tokens": 5});
        let cost = |stdout: &str, model| parse_codex_exec_jsonl(stdout, model).unwrap().cost_usd;
        assert!(cost(&codex(full.clone()), "gpt-6.2-sol").is_some());
        assert_eq!(cost(&codex(full.clone()), "a-local-model"), None);
        assert_eq!(cost(&codex(partial.clone()), "gpt-6.2-sol"), None);
        assert_eq!(
            cost(&format!("{}\n{}", codex(full), codex(partial)), "gpt-6.2-sol"),
            None
        );

        assert_eq!(parse_claude_json(r#"{"result":"a"}"#).unwrap().cost_usd, None);
        let agy = r#"{"response":"a","usage":{"input_tokens":10}}"#;
        assert_eq!(parse_agy_json(agy, "gemini-4-neon-medium").unwrap().cost_usd, None);
    }

    #[test]
    fn a_window_without_a_checkpoint_fails_only_the_arms_that_need_one() {
        let (_, probe) = sample_window_and_probe();
        let window = saved_window(&probe, None);
        for arm in EvalArm::ALL {
            let prepared = prepare_probe(
                Harness::Claude,
                Path::new("ctxctl"),
                Path::new("/eval"),
                "opus",
                &window,
                &probe,
                arm,
            );
            match arm {
                EvalArm::NativeCompact | EvalArm::NativePlusLookup => assert!(prepared.is_ok(), "{arm:?}"),
                EvalArm::ClearNoLookup | EvalArm::ClearPlusLookup => {
                    assert_eq!(prepared.unwrap_err(), ProbeFailure::NoCheckpoint, "{arm:?}");
                }
            }
        }
    }

    fn record(probe_id: &str, category: ProbeCategory, arm: EvalArm, outcome: ProbeOutcome) -> ProbeRunRecord {
        ProbeRunRecord {
            window_id: "w".into(),
            session_id: "s".into(),
            probe_id: probe_id.into(),
            category,
            compaction_k: 3,
            arm,
            outcome,
        }
    }

    fn scored(score: f64, cost_usd: Option<f64>) -> ProbeOutcome {
        ProbeOutcome::Scored(ScoredProbe {
            score,
            cost_usd,
            answer_preview: "answer".into(),
        })
    }

    fn report(records: Vec<ProbeRunRecord>) -> EvalRunReport {
        aggregate_report(EvalRun {
            harness: Some(Harness::Claude),
            made_by: Some(BTreeMap::from([(Harness::Claude, MadeBy::this_build(Harness::Claude))])),
            model: "opus".into(),
            gates: EvalGates::default(),
            records,
        })
    }

    fn complete_records() -> Vec<ProbeRunRecord> {
        let mut records = Vec::new();
        for (probe_id, category) in [
            ("trail", ProbeCategory::ArtifactTrail),
            ("id", ProbeCategory::ExactIdentifier),
        ] {
            for (arm, score) in [
                (EvalArm::NativeCompact, 0.2),
                (EvalArm::NativePlusLookup, 0.9),
                (EvalArm::ClearNoLookup, 0.5),
                (EvalArm::ClearPlusLookup, 1.0),
            ] {
                records.push(record(probe_id, category, arm, scored(score, Some(0.1))));
            }
        }
        records
    }

    #[test]
    fn a_probe_that_failed_in_one_arm_is_counted_and_left_out_of_every_stage_figure() {
        let whole = report(complete_records());
        assert_eq!(whole.stage1_decision, GateDecision::Go);
        assert_eq!(whole.stage2_decision, GateDecision::Go);

        let mut records = complete_records();
        for (probe_id, category) in [
            ("trail-2", ProbeCategory::ArtifactTrail),
            ("id-2", ProbeCategory::ExactIdentifier),
        ] {
            let failed = ProbeOutcome::Failed {
                failure: ProbeFailure::NoCheckpoint,
            };
            records.push(record(
                probe_id,
                category,
                EvalArm::NativePlusLookup,
                scored(0.0, Some(9.0)),
            ));
            records.push(record(probe_id, category, EvalArm::ClearPlusLookup, failed));
        }
        let partial = report(records);

        assert_eq!(partial.stage1_vs_native, whole.stage1_vs_native);
        assert_eq!(partial.stage1_identifier_acc_pct, whole.stage1_identifier_acc_pct);
        assert_eq!(partial.stage2_vs_stage1_all, whole.stage2_vs_stage1_all);
        assert_eq!(partial.stage2_vs_stage1_k3, whole.stage2_vs_stage1_k3);
        assert_eq!(partial.stage2_trail_diff_pp, whole.stage2_trail_diff_pp);
        assert_eq!(partial.stage2_cost_ratio, whole.stage2_cost_ratio);

        let arm = |wanted| partial.arms.iter().find(|summary| summary.arm == wanted).unwrap();
        let clear = arm(EvalArm::ClearPlusLookup);
        assert_eq!((clear.scored, clear.not_recorded), (2, 0));
        assert_eq!(clear.failed, BTreeMap::from([("no checkpoint", 2)]));
        let native = arm(EvalArm::NativeCompact);
        assert_eq!((native.scored, native.not_recorded), (2, 2));
        assert_eq!(native.failed, BTreeMap::new());
    }

    #[test]
    fn a_run_that_scored_nothing_has_no_figures() {
        let report = report(vec![record(
            "id",
            ProbeCategory::ExactIdentifier,
            EvalArm::NativeCompact,
            ProbeOutcome::Failed {
                failure: ProbeFailure::Exited {
                    status: "exit status: 1".into(),
                    stderr: "overloaded".into(),
                },
            },
        )]);
        for arm in &report.arms {
            assert_eq!((arm.scored, arm.mean_pct, arm.total_cost_usd), (0, None, None));
        }
        assert_eq!(report.stage2_cost_ratio, None);
        assert!(matches!(report.stage1_decision, GateDecision::Inconclusive(_)));
        assert!(matches!(report.stage2_decision, GateDecision::Inconclusive(_)));
    }

    #[test]
    fn a_results_file_reads_back_the_same_and_an_older_one_has_unknown_costs_where_it_says_zero() {
        let mut records = complete_records();
        records.push(record(
            "id-2",
            ProbeCategory::ExactIdentifier,
            EvalArm::ClearPlusLookup,
            ProbeOutcome::Failed {
                failure: ProbeFailure::NoCheckpoint,
            },
        ));
        let saved = serde_json::to_value(report(records)).unwrap();
        let reread: EvalRun = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(aggregate_report(reread)).unwrap(), saved);

        let row = |arm: &str, score: f64| {
            json!({
                "window_id": "w", "session_id": "s", "probe_id": "trail", "category": "artifact_trail",
                "compaction_k": 3, "arm": arm, "score": score, "cost_usd": 0.0, "answer_preview": "a",
            })
        };
        let older = json!({
            "model": "a-local-model",
            "gates": EvalGates::default(),
            "records": [row("native-plus-lookup", 0.5), row("clear-plus-lookup", 1.0)],
            "stage1_vs_native": {"diff_pp": 0.0, "n_probes": 0},
            "stage1_identifier_acc_pct": 0.0,
            "stage2_decision": "go",
        });
        let older = aggregate_report(serde_json::from_value(older).unwrap());
        assert_eq!(older.run.made_by, None);
        assert_eq!(older.stage2_vs_stage1_k3.map(|k3| k3.n_probes), Some(1));
        assert_eq!(
            older.stage2_decision,
            GateDecision::Inconclusive(vec![InconclusiveReason::UnknownCost])
        );
    }

    #[test]
    fn an_arm_is_saved_under_the_name_that_reports_give_it_and_older_names_still_load() {
        for arm in EvalArm::ALL {
            assert_eq!(json!(arm), arm.as_str());
        }
        let older = [
            "native-compact",
            "native-plus-lookup",
            "clear-no-lookup",
            "clear-plus-lookup",
        ];
        for (name, arm) in older.into_iter().zip(EvalArm::ALL) {
            assert_eq!(serde_json::from_value::<EvalArm>(json!(name)).unwrap(), arm);
            assert_eq!(serde_json::from_value::<EvalArm>(json!(arm)).unwrap(), arm);
        }
    }

    #[test]
    fn a_probe_reads_the_archive_only_up_to_the_cutoff_and_only_when_its_arm_allows_lookup() {
        let (window, probe) = sample_window_and_probe();
        for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
            for arm in EvalArm::ALL {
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
    fn shared_runner_scores_answers_and_reports_errors_for_all_harnesses() {
        let (_, probe) = sample_window_and_probe();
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
            let prepared = prints(&payload);
            let scratch_path = prepared._scratch.path().to_path_buf();
            let scored =
                run_prepared_probe(harness, prepared, model, &probe).expect("fake probe command should succeed");
            assert!(!scratch_path.exists(), "scratch dir should be removed after run");
            assert!((scored.score - expected_score).abs() < 1e-9);
            assert_cost(scored.cost_usd, expected_cost);
            assert_eq!(scored.answer_preview.chars().count(), expected_preview_len);
        }

        // Cleans up scratch after a non-zero exit too.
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
            &probe,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ProbeFailure::Exited {
                status: "exit status: 7".into(),
                stderr: "boom".into()
            }
        );
        assert!(!scratch_path.exists());

        // And after a harness that never started.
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
            &probe,
        )
        .unwrap_err();
        assert!(matches!(err, ProbeFailure::NotLaunched { .. }), "{err:?}");
        assert!(!scratch_path.exists());
    }

    /// A program at `path` that does what `script` says. A shell writes it, because a file that this process
    /// has open for writing can't be run, and a process that another test starts would keep it open.
    fn write_program(path: &Path, script: &str) {
        let written = Command::new("sh")
            .args(["-c", r#"printf '#!/bin/sh\n%s\n' "$1" > "$0" && chmod +x "$0""#])
            .args([path.as_os_str(), script.as_ref()])
            .status();
        assert!(written.unwrap().success());
    }

    #[test]
    fn a_ctxctl_from_another_build_is_refused() {
        let (window, _) = sample_window_and_probe();
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("ctxctl");
        let check = |script: &str| {
            write_program(&bin, script);
            check_ctxctl(&bin, &window)
        };
        let server = |version: &str, archive: &str| {
            let answer = json!({"id": 1, "result": {"serverInfo": {"version": version}}});
            format!(
                r#"cat > /dev/null; mkdir -p "$CTXCTL_STATE_DIR/sessions"
                   touch "$CTXCTL_STATE_DIR/sessions/{archive}"; echo '{answer}'"#
            )
        };
        let version = env!("CARGO_PKG_VERSION");
        let archive = archive_of_this_build(&window).unwrap();

        assert_eq!(check(&server(version, &archive)), Ok(()));
        for (script, reason) in [
            (server("0.0.1", &archive), "is ctxctl 0.0.1, not "),
            (
                server(version, "a-0.0.0.db"),
                "it names a claude archive a-0.0.0.db, not ",
            ),
            (
                "echo 'unexpected argument --eval-reader' >&2; exit 2".into(),
                "unexpected argument --eval-reader",
            ),
            ("cat > /dev/null".into(), "it doesn't say its version"),
        ] {
            let refused = check(&script).unwrap_err();
            assert!(refused.contains(reason), "{refused}");
        }
        assert!(check_ctxctl(&dir.path().join("missing"), &window).is_err());
    }

    /// Stands in for a harness that prints `stdout` and exits normally.
    fn prints(stdout: &str) -> PreparedProbe {
        let mut command = Command::new("printf");
        command.args(["%s", stdout]);
        PreparedProbe {
            command,
            _scratch: TempDir::new().unwrap(),
        }
    }
}
