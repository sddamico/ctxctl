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

use clap::{Parser, Subcommand, ValueEnum};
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

impl From<SplitArg> for Split {
    fn from(s: SplitArg) -> Self {
        match s {
            SplitArg::Dev => Split::Dev,
            SplitArg::HeldOut => Split::HeldOut,
        }
    }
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
                split: split.into(),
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
                split: split.into(),
                harness: harness.into(),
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
