//! Everything that the eval prints.

#![expect(clippy::print_stderr, clippy::print_stdout, reason = "this is where the eval prints")]

use ctxctl_domain::Harness;

use crate::bootstrap::BootstrapResult;
use crate::corpus::{CorpusManifest, Split, summarize_manifest};
use crate::gates::GateDecision;
use crate::replay::{Extraction, Progress, Saved};
use crate::runner::{ArmSummary, EvalRunReport, ProbeOutcome};

pub fn error(message: &str) {
    eprintln!("ctxctl-eval: {message}");
}

pub fn scanned(manifest: &Saved<CorpusManifest>) {
    println!(
        "Scanned {} multi-compaction sessions -> {}",
        manifest.content.sessions.len(),
        manifest.path.display()
    );
    for (k, v) in summarize_manifest(&manifest.content) {
        println!("  {k}: {v}");
    }
}

pub fn extracted(split: Split, extraction: &Extraction) {
    let windows = &extraction.windows;
    let distinct: usize = windows.content.iter().map(|w| w.probes.len()).sum();
    println!(
        "Extracted {} {} windows ({distinct} distinct deterministic probes, strictly <= t_cut) -> {}",
        windows.content.len(),
        split.as_str(),
        windows.path.display()
    );
    println!(
        "Left out {} repeated probes, and {} compactions whose native summary is missing or encrypted",
        extraction.left_out.repeated_probes, extraction.left_out.without_summary
    );
    for related in &extraction.related_sessions {
        let [one, other] = &related.sessions;
        println!(
            "Not independent: {one} and {other} share {:.0}% of the shorter one's events",
            related.shared_pct
        );
    }
}

pub fn progress(progress: Progress<'_>) {
    match progress {
        Progress::Started { job, harness, probes } => eprintln!(
            "[eval:{}] probe {}/{probes} ({}, k={}) arm={}",
            harness.as_str(),
            job.probe_number,
            job.probe.probe_id,
            job.window.compaction_k,
            job.arm.as_str()
        ),
        Progress::Finished(record) => {
            if let ProbeOutcome::Failed { failure } = &record.outcome {
                eprintln!(
                    "  [warn] {} arm={} failed: {failure:?}",
                    record.probe_id,
                    record.arm.as_str()
                );
            }
        }
    }
}

pub fn saved_report(report: &Saved<EvalRunReport>) {
    println!("Saved full report -> {}", report.path.display());
}

pub fn report(r: &EvalRunReport) {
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
