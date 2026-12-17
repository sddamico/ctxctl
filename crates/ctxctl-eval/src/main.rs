use clap::{Parser, Subcommand};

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
    /// Run Tier 1 historical replay recall and controlled multi-compaction drift evaluations.
    Replay,
    /// Run Tier 2 staged online frontier A/B benchmarks.
    Ab,
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Replay => println!("ctxctl-eval replay: not yet implemented (Phase 2)"),
        Command::Ab => println!("ctxctl-eval ab: not yet implemented (Phase 4)"),
    }
}
