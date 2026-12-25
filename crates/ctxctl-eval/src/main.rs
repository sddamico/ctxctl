mod bootstrap;
mod checkpoint;
mod corpus;
mod gates;
mod made_by;
mod probes;
mod runner;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::iter::successors;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, PoisonError};

use clap::{Parser, Subcommand, ValueEnum};
use ctxctl_app::{AppConfig, CtxApp, SystemClock};
use ctxctl_domain::{Clock, Harness};
use tempfile::TempDir;

use crate::bootstrap::BootstrapResult;
use crate::corpus::{CorpusManifest, Split, scan_local_corpus, summarize_manifest};
use crate::gates::{EvalGates, GateDecision};
use crate::probes::{ReplayWindow, extract_windows, read_windows};
use crate::runner::{
    ArmSummary, EvalArm, EvalRun, EvalRunReport, ProbeOutcome, aggregate_report, check_ctxctl, default_ctxctl_bin,
    execute_probe,
};

#[derive(Parser)]
#[command(name = "ctxctl-eval", version, about = "Tier 1 replay evaluation runner")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Tier 1 historical session replay recall and multi-compaction drift evaluation.
    Replay {
        #[command(subcommand)]
        action: ReplayAction,
    },
}

#[derive(Subcommand)]
enum ReplayAction {
    /// Scan local Claude/Codex transcripts and write a lineage-split dev/held-out manifest outside git.
    Scan {
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
    },
    /// Extract frozen replay windows and deterministic probes strictly <= t_cut.
    Extract {
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "dev")]
        split: SplitArg,
        #[arg(long, default_value_t = 10)]
        max_windows: usize,
        #[arg(long, default_value_t = 1)]
        max_per_session: usize,
        #[arg(long, default_value_t = 6)]
        max_probes_per_window: usize,
    },
    /// Execute paired single-probe turns via `claude`, `codex`, or `agy` and score against predeclared gates.
    Run {
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "dev")]
        split: SplitArg,
        #[arg(long, value_enum, default_value = "claude")]
        harness: HarnessArg,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value_t = 12)]
        max_probes: usize,
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        #[arg(long)]
        ctxctl_bin: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Print a summary table and Stage 1/2 gate verdict from a saved results file.
    Report {
        #[arg(long)]
        results: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum SplitArg {
    Dev,
    HeldOut,
}

#[derive(Clone, Copy, ValueEnum)]
enum HarnessArg {
    Claude,
    Codex,
    Agy,
}

impl From<HarnessArg> for Harness {
    fn from(h: HarnessArg) -> Self {
        match h {
            HarnessArg::Claude => Harness::Claude,
            HarnessArg::Codex => Harness::Codex,
            HarnessArg::Agy => Harness::Agy,
        }
    }
}

fn default_model_for(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "opus",
        Harness::Codex => "gpt-6.2-sol",
        Harness::Agy => "gemini-4-neon-medium",
    }
}

impl From<SplitArg> for Split {
    fn from(s: SplitArg) -> Self {
        match s {
            SplitArg::Dev => Split::Dev,
            SplitArg::HeldOut => Split::HeldOut,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cfg = AppConfig::from_env();
    let res = match cli.command {
        Command::Replay { action } => run_replay(&cfg, action),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ctxctl-eval: {e}");
            ExitCode::FAILURE
        }
    }
}

fn default_corpus_dir(cfg: &AppConfig, override_dir: Option<PathBuf>) -> PathBuf {
    override_dir.unwrap_or_else(|| cfg.state_dir.join("eval-corpus"))
}

fn split_slug(split: Split) -> &'static str {
    match split {
        Split::Dev => "dev",
        Split::HeldOut => "held-out",
    }
}

fn open_app(config: &AppConfig, state_dir: PathBuf) -> Result<CtxApp, String> {
    let mut config = config.clone();
    config.state_dir = state_dir;
    CtxApp::open(config, Arc::new(SystemClock)).map_err(|e| with_causes(&e))
}

/// An error and what caused it. An app's error leaves out what went wrong in the archive.
fn with_causes(err: &(dyn Error + 'static)) -> String {
    let chain: Vec<String> = successors(Some(err), |&err| err.source())
        .map(ToString::to_string)
        .collect();
    chain.join(": ")
}

fn run_replay(cfg: &AppConfig, action: ReplayAction) -> Result<(), String> {
    match action {
        ReplayAction::Scan { corpus_dir } => {
            let dir = default_corpus_dir(cfg, corpus_dir);
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            // Beside the corpus, because a session's archive can be too large for a `/tmp` in memory.
            let scratch = TempDir::new_in(&dir).map_err(|e| e.to_string())?;
            let app = open_app(cfg, scratch.path().into())?;
            let manifest = scan_local_corpus(&app, SystemClock.now_unix_secs())?;
            let path = dir.join("manifest.json");
            fs::write(
                &path,
                serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let summary = summarize_manifest(&manifest);
            println!(
                "Scanned {} multi-compaction sessions -> {}",
                manifest.sessions.len(),
                path.display()
            );
            for (k, v) in summary {
                println!("  {k}: {v}");
            }
            Ok(())
        }
        ReplayAction::Extract {
            corpus_dir,
            split,
            max_windows,
            max_per_session,
            max_probes_per_window,
        } => {
            let dir = default_corpus_dir(cfg, corpus_dir);
            let manifest_raw = fs::read_to_string(dir.join("manifest.json")).map_err(|e| e.to_string())?;
            let manifest: CorpusManifest = serde_json::from_str(&manifest_raw).map_err(|e| e.to_string())?;
            let target_split: Split = split.into();
            let app = open_app(cfg, dir.join("archive-state"))?;

            let mut windows: Vec<ReplayWindow> = Vec::new();
            for cand in manifest.sessions.iter().filter(|s| s.split == target_split) {
                if windows.len() >= max_windows {
                    break;
                }
                let extracted = extract_windows(&app, cand, max_probes_per_window)?;
                // Take at most `max_per_session` highest-k windows per session so cluster bootstrap spans distinct sessions.
                for w in extracted.into_iter().rev().take(max_per_session.max(1)) {
                    if windows.len() >= max_windows {
                        break;
                    }
                    windows.push(w);
                }
            }
            let out_path = dir.join(format!("windows-{}.json", split_slug(target_split)));
            fs::write(
                &out_path,
                serde_json::to_string_pretty(&windows).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let total_probes: usize = windows.iter().map(|w| w.probes.len()).sum();
            println!(
                "Extracted {} {} windows ({} deterministic probes, strictly <= t_cut) -> {}",
                windows.len(),
                split_slug(target_split),
                total_probes,
                out_path.display()
            );
            Ok(())
        }
        ReplayAction::Run {
            corpus_dir,
            split,
            harness,
            model,
            max_probes,
            concurrency,
            ctxctl_bin,
            output,
        } => {
            let dir = default_corpus_dir(cfg, corpus_dir);
            let target_split: Split = split.into();
            let target_harness: Harness = harness.into();
            let model = model.unwrap_or_else(|| default_model_for(target_harness).to_string());
            let win_path = dir.join(format!("windows-{}.json", split_slug(target_split)));
            let windows = read_windows(&fs::read_to_string(&win_path).map_err(|e| e.to_string())?)
                .map_err(|e| format!("{}: {e}", win_path.display()))?;
            let bin = ctxctl_bin.unwrap_or_else(default_ctxctl_bin);
            let eval_state_dir = dir.join("archive-state");

            let mut jobs: Vec<(usize, &ReplayWindow, &crate::probes::EvalProbe, EvalArm)> = Vec::new();
            let mut probes_selected = 0usize;
            for w in &windows {
                for p in &w.probes {
                    if probes_selected >= max_probes {
                        break;
                    }
                    probes_selected = probes_selected.saturating_add(1);
                    for arm in EvalArm::ALL {
                        jobs.push((probes_selected, w, p, arm));
                    }
                }
                if probes_selected >= max_probes {
                    break;
                }
            }

            let mut made_by = BTreeMap::new();
            for (_, window, ..) in &jobs {
                if made_by.insert(window.harness, window.made_by.clone()).is_none() {
                    check_ctxctl(&bin, window)?;
                }
            }

            let workers = concurrency.clamp(1, 8);
            let next_idx = std::sync::atomic::AtomicUsize::new(0);
            let records = std::sync::Mutex::new(Vec::new());
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| {
                        loop {
                            let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(&(probe_num, w, p, arm)) = jobs.get(i) else {
                                break;
                            };
                            eprintln!(
                                "[eval:{}] probe {probe_num}/{probes_selected} ({}, k={}) arm={}",
                                target_harness.as_str(),
                                p.probe_id,
                                w.compaction_k,
                                arm.as_str()
                            );
                            let record = execute_probe(target_harness, &bin, &eval_state_dir, &model, w, p, arm);
                            if let ProbeOutcome::Failed { failure } = &record.outcome {
                                eprintln!("  [warn] {} arm={} failed: {failure:?}", p.probe_id, arm.as_str());
                            }
                            records.lock().unwrap_or_else(PoisonError::into_inner).push(record);
                        }
                    });
                }
            });
            let records = records.into_inner().unwrap_or_else(PoisonError::into_inner);

            let report = aggregate_report(EvalRun {
                harness: Some(target_harness),
                made_by: Some(made_by),
                model,
                gates: EvalGates::default(),
                records,
            });
            let res_path = output.unwrap_or_else(|| match target_harness {
                Harness::Claude => dir.join(format!("results-{}.json", split_slug(target_split))),
                Harness::Codex | Harness::Agy => dir.join(format!(
                    "results-{}-{}.json",
                    split_slug(target_split),
                    target_harness.as_str()
                )),
            });
            fs::write(
                &res_path,
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            print_report(&report);
            println!("Saved full report -> {}", res_path.display());
            Ok(())
        }
        ReplayAction::Report { results } => {
            let run: EvalRun = serde_json::from_str(&fs::read_to_string(&results).map_err(|e| e.to_string())?)
                .map_err(|e| format!("{} isn't a results file: {e}", results.display()))?;
            print_report(&aggregate_report(run));
            Ok(())
        }
    }
}

fn print_report(r: &EvalRunReport) {
    let harness_label = r.run.harness.map(Harness::as_str).unwrap_or("claude");
    println!(
        "=== ctxctl Tier 1 Replay Report (harness: {harness_label}, model: {}) ===",
        r.run.model
    );
    match &r.run.made_by {
        Some(made_by) => {
            for (harness, made_by) in made_by {
                println!("Windows of {} sessions made by {made_by}", harness.as_str());
            }
        }
        None => println!("Windows made by unknown versions"),
    }
    println!(
        "{:<20} {:>7} {:>7} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "Arm", "Scored", "Failed", "Overall", "Trail", "ExactID", "HumanAsk", "Total $"
    );
    for arm in &r.arms {
        println!(
            "{:<20} {:>7} {:>7} {:>10} {:>10} {:>10} {:>10} {:>10}",
            arm.arm.as_str(),
            arm.scored,
            arm.failed.values().sum::<usize>(),
            percent(arm.mean_pct),
            percent(arm.trail_pct),
            percent(arm.identifier_pct),
            percent(arm.human_ask_pct),
            arm.total_cost_usd
                .map_or_else(|| "unknown".into(), |cost| format!("{cost:.3}")),
        );
    }
    for arm in &r.arms {
        if let Some(reasons) = why_unscored(arm) {
            println!("Not scored in {}: {reasons}", arm.arm.as_str());
        }
    }
    println!();
    println!("Stage 1 (native+lookup vs native):  {}", comparison(r.stage1_vs_native));
    println!(
        "Stage 1 exact identifier accuracy:  {}",
        percent(r.stage1_identifier_acc_pct)
    );
    println!(
        "Stage 2 vs Stage 1 (all k):         {}",
        comparison(r.stage2_vs_stage1_all)
    );
    println!(
        "Stage 2 vs Stage 1 (k >= 3):        {}",
        comparison(r.stage2_vs_stage1_k3)
    );
    println!(
        "Stage 2 vs Stage 1 trail and cost:  {}, {}",
        r.stage2_trail_diff_pp
            .map_or_else(|| "no data".into(), |diff| format!("{diff:+.1} pp")),
        r.stage2_cost_ratio
            .map_or_else(|| "cost unknown".into(), |ratio| format!("{ratio:.2}x the cost")),
    );
    println!(
        "Verdicts -> Stage 1: {} | Stage 2: {}",
        verdict(&r.stage1_decision),
        verdict(&r.stage2_decision)
    );
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "no data".into(), |value| format!("{value:.1}%"))
}

fn why_unscored(arm: &ArmSummary) -> Option<String> {
    let mut reasons: Vec<String> = arm
        .failed
        .iter()
        .map(|(reason, count)| format!("{count} {reason}"))
        .collect();
    if arm.not_recorded > 0 {
        reasons.push(format!("{} not recorded", arm.not_recorded));
    }
    (!reasons.is_empty()).then(|| reasons.join(", "))
}

fn comparison(result: Option<BootstrapResult>) -> String {
    result.map_or_else(
        || "no probe was scored in both arms".into(),
        |r| {
            format!(
                "{:.1}% -> {:.1}%  ({:+.1} pp, 95% CI [{:+.1}, {:+.1}], n={} probes / {} sessions)",
                r.mean_baseline_pct,
                r.mean_treatment_pct,
                r.diff_pp,
                r.ci95_low_pp,
                r.ci95_high_pp,
                r.n_probes,
                r.n_sessions,
            )
        },
    )
}

fn verdict(decision: &GateDecision) -> String {
    match decision {
        GateDecision::Go => "Go".into(),
        GateDecision::NoGo => "NoGo".into(),
        GateDecision::Inconclusive(reasons) => {
            let reasons: Vec<&str> = reasons.iter().map(|reason| reason.as_str()).collect();
            format!("Inconclusive ({})", reasons.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::made_by::MadeBy;

    /// Goes through a run up to its first probe.
    fn run_without_probes(made_by: Option<Value>) -> Result<(), String> {
        let dir = TempDir::new().unwrap();
        let mut window = json!({
            "window_id": "codex:t#k1",
            "session_id": "codex:t",
            "session_key": {"Codex": {"thread_id": "t"}},
            "harness": "codex",
            "split": "dev",
            "project_lineage": "repo:demo",
            "transcript_path": "/work/rollout.jsonl",
            "compaction_k": 1,
            "cutoff_seq": 211,
            "native_summary": "summary",
            "domain_checkpoint": "summary",
            "stage1_injection": "injection",
            "probes": [],
        });
        if let Some(made_by) = made_by {
            window["made_by"] = made_by;
        }
        fs::write(dir.path().join("windows-dev.json"), json!([window]).to_string()).unwrap();
        let action = ReplayAction::Run {
            corpus_dir: Some(dir.path().into()),
            split: SplitArg::Dev,
            harness: HarnessArg::Codex,
            model: None,
            max_probes: 0,
            concurrency: 1,
            ctxctl_bin: Some("/no/such/ctxctl".into()),
            output: None,
        };
        run_replay(&AppConfig::rooted_at(dir.path()), action)
    }

    #[test]
    fn a_run_refuses_windows_that_other_versions_made() {
        let ours = json!(MadeBy::this_build(Harness::Codex));
        assert_eq!(run_without_probes(Some(ours.clone())), Ok(()));

        let refused = run_without_probes(None).unwrap_err();
        assert!(refused.contains("codex:t#k1 doesn't say what made it"), "{refused}");
        assert!(refused.contains("replay extract"), "{refused}");
        for (name, other) in [
            ("ctxctl", json!("0.0.1")),
            ("schema", json!(0)),
            ("parser", json!(3)),
            ("redactor", json!(0)),
        ] {
            let mut theirs = ours.clone();
            theirs[name] = other.clone();
            let refused = run_without_probes(Some(theirs)).unwrap_err();
            let difference = format!("({name} {}, not ", other.to_string().trim_matches('"'));
            assert!(refused.contains(&difference), "{refused}");
        }
    }
}
