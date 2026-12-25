#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "`print.rs` does it, from the typed results of the other modules"
)]

mod backend;
mod bootstrap;
mod checkpoint;
mod corpus;
mod gates;
mod made_by;
mod print;
mod probe_set;
mod probes;
mod replay;
mod runner;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Parser, Subcommand};
use ctxctl_app::AppConfig;
use ctxctl_domain::Harness;

use crate::corpus::Split;
use crate::replay::{CorpusDir, ExtractRequest, RunRequest};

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
    /// Extract frozen replay windows and deterministic probes strictly <= t_cut, each question once.
    Extract {
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
        #[arg(long, value_parser = split_name(), default_value = Split::Dev.as_str())]
        split: Split,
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
        #[arg(long, value_parser = split_name(), default_value = Split::Dev.as_str())]
        split: Split,
        #[arg(long, value_parser = harness_name(), default_value = Harness::Claude.as_str())]
        harness: Harness,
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

fn split_name() -> impl TypedValueParser<Value = Split> {
    PossibleValuesParser::new(Split::ALL.map(Split::as_str)).try_map(|name| name.parse::<Split>())
}

fn harness_name() -> impl TypedValueParser<Value = Harness> {
    PossibleValuesParser::new(Harness::ALL.map(Harness::as_str)).try_map(|name| name.parse::<Harness>())
}

fn main() -> ExitCode {
    let Command::Replay { action } = Cli::parse().command;
    match run_replay(&AppConfig::from_env(), action) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            print::error(&e);
            ExitCode::FAILURE
        }
    }
}

fn run_replay(config: &AppConfig, action: ReplayAction) -> Result<(), String> {
    let corpus = |dir: Option<PathBuf>| dir.map_or_else(|| CorpusDir::of(config), CorpusDir::at);
    match action {
        ReplayAction::Scan { corpus_dir } => {
            print::scanned(&replay::scan(config, &corpus(corpus_dir))?);
        }
        ReplayAction::Extract {
            corpus_dir,
            split,
            max_windows,
            max_per_session,
            max_probes_per_window,
        } => {
            let request = ExtractRequest {
                split,
                max_windows,
                max_per_session,
                max_probes_per_window,
            };
            print::extracted(request.split, &replay::extract(config, &corpus(corpus_dir), &request)?);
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
            let request = RunRequest {
                split,
                harness,
                model,
                max_probes,
                concurrency,
                ctxctl_bin,
                output,
            };
            let saved = replay::run(&corpus(corpus_dir), request, print::progress)?;
            print::report(&saved.content);
            print::saved_report(&saved);
        }
        ReplayAction::Report { results } => print::report(&replay::report(&results)?),
    }
    Ok(())
}
