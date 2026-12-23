mod bootstrap;
mod corpus;
mod probes;
mod runner;

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::PoisonError;

use clap::{Parser, Subcommand, ValueEnum};
use ctxctl_app::{AppConfig, SystemClock};
use ctxctl_domain::{Clock, Harness};
use ctxctl_store::ArchiveStore;

use crate::corpus::{CorpusManifest, Split, scan_local_corpus, summarize_manifest};
use crate::probes::{ReplayWindow, extract_windows};
use crate::runner::{EvalArm, EvalRunReport, aggregate_report, default_ctxctl_bin, execute_probe};

#[derive(Parser)]
#[command(
    name = "ctxctl-eval",
    version,
    about = "Tier 1 replay and Tier 2 A/B evaluation runner"
)]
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
    /// Tier 2 staged online frontier A/B benchmarks (Phase 4).
    Ab,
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
        Command::Ab => {
            println!("ctxctl-eval ab: reserved for Phase 4 (gated on Phase 2 Tier 1 eval results)");
            Ok(())
        }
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

fn run_replay(cfg: &AppConfig, action: ReplayAction) -> Result<(), String> {
    match action {
        ReplayAction::Scan { corpus_dir } => {
            let dir = default_corpus_dir(cfg, corpus_dir);
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let manifest = scan_local_corpus(cfg, SystemClock.now_unix_secs());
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
            let eval_store = ArchiveStore::open(dir.join("archive-state")).map_err(|e| e.to_string())?;

            let mut windows: Vec<ReplayWindow> = Vec::new();
            for cand in manifest.sessions.iter().filter(|s| s.split == target_split) {
                if windows.len() >= max_windows {
                    break;
                }
                let extracted = extract_windows(&eval_store, cand, max_probes_per_window)?;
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
            let windows: Vec<ReplayWindow> =
                serde_json::from_str(&fs::read_to_string(&win_path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            let bin = ctxctl_bin.unwrap_or_else(default_ctxctl_bin);
            let eval_state_dir = dir.join("archive-state");
            let arms = [
                EvalArm::NativeCompact,
                EvalArm::NativePlusLookup,
                EvalArm::ClearNoLookup,
                EvalArm::ClearPlusLookup,
            ];

            let mut jobs: Vec<(usize, &ReplayWindow, &crate::probes::EvalProbe, EvalArm)> = Vec::new();
            let mut probes_selected = 0usize;
            for w in &windows {
                for p in &w.probes {
                    if probes_selected >= max_probes {
                        break;
                    }
                    probes_selected = probes_selected.saturating_add(1);
                    for arm in arms {
                        jobs.push((probes_selected, w, p, arm));
                    }
                }
                if probes_selected >= max_probes {
                    break;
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
                            match execute_probe(target_harness, &bin, &eval_state_dir, &model, w, p, arm) {
                                Ok(rec) => records.lock().unwrap_or_else(PoisonError::into_inner).push(rec),
                                Err(err) => eprintln!("  [warn] skipped due to error: {err}"),
                            }
                        }
                    });
                }
            });
            let records = records.into_inner().unwrap_or_else(PoisonError::into_inner);

            let report = aggregate_report(target_harness, model, records);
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
            let report: EvalRunReport = serde_json::from_str(&fs::read_to_string(&results).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            print_report(&report);
            Ok(())
        }
    }
}

fn print_report(r: &EvalRunReport) {
    use crate::probes::ProbeCategory;

    let harness_label = r.harness.map(Harness::as_str).unwrap_or("claude");
    println!(
        "=== ctxctl Tier 1 Replay Report (harness: {harness_label}, model: {}) ===",
        r.model
    );
    println!(
        "{:<20} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "Arm", "Overall", "Trail", "ExactID", "HumanAsk", "Total $"
    );
    for arm in [
        EvalArm::NativeCompact,
        EvalArm::NativePlusLookup,
        EvalArm::ClearNoLookup,
        EvalArm::ClearPlusLookup,
    ] {
        let arm_recs: Vec<_> = r.records.iter().filter(|rec| rec.arm == arm).collect();
        let mean = |cat: Option<ProbeCategory>| -> f64 {
            let xs: Vec<f64> = arm_recs
                .iter()
                .filter(|rec| cat.is_none_or(|c| rec.category == c))
                .map(|rec| rec.score)
                .collect();
            if xs.is_empty() {
                0.0
            } else {
                xs.iter().sum::<f64>() / xs.len() as f64 * 100.0
            }
        };
        let total_cost: f64 = arm_recs.iter().map(|rec| rec.cost_usd).sum();
        println!(
            "{:<20} {:>9.1}% {:>9.1}% {:>9.1}% {:>9.1}% {:>9.3}",
            arm.as_str(),
            mean(None),
            mean(Some(ProbeCategory::ArtifactTrail)),
            mean(Some(ProbeCategory::ExactIdentifier)),
            mean(Some(ProbeCategory::HumanAsk)),
            total_cost
        );
    }
    println!();
    println!(
        "Stage 1 (native+lookup vs native):  {:.1}% -> {:.1}%  ({:+.1} pp, 95% CI [{:+.1}, {:+.1}], n={} probes / {} sessions)",
        r.stage1_vs_native.mean_baseline_pct,
        r.stage1_vs_native.mean_treatment_pct,
        r.stage1_vs_native.diff_pp,
        r.stage1_vs_native.ci95_low_pp,
        r.stage1_vs_native.ci95_high_pp,
        r.stage1_vs_native.n_probes,
        r.stage1_vs_native.n_sessions,
    );
    println!(
        "Stage 1 exact identifier accuracy:  {:.1}%",
        r.stage1_identifier_acc_pct
    );
    println!(
        "Stage 2 vs Stage 1 (all k):         {:.1}% -> {:.1}%  ({:+.1} pp, 95% CI [{:+.1}, {:+.1}], n={})",
        r.stage2_vs_stage1_all.mean_baseline_pct,
        r.stage2_vs_stage1_all.mean_treatment_pct,
        r.stage2_vs_stage1_all.diff_pp,
        r.stage2_vs_stage1_all.ci95_low_pp,
        r.stage2_vs_stage1_all.ci95_high_pp,
        r.stage2_vs_stage1_all.n_probes,
    );
    println!(
        "Stage 2 vs Stage 1 (k >= 3):        {:.1}% -> {:.1}%  ({:+.1} pp, 95% CI [{:+.1}, {:+.1}], n={})",
        r.stage2_vs_stage1_k3.mean_baseline_pct,
        r.stage2_vs_stage1_k3.mean_treatment_pct,
        r.stage2_vs_stage1_k3.diff_pp,
        r.stage2_vs_stage1_k3.ci95_low_pp,
        r.stage2_vs_stage1_k3.ci95_high_pp,
        r.stage2_vs_stage1_k3.n_probes,
    );
    println!(
        "Verdicts -> Stage 1: {:?} | Stage 2: {:?}",
        r.stage1_decision, r.stage2_decision
    );
}
