use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask", about = "Build and verification tasks for ctxctl")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Generate or verify the three native harness plugin trees (claude, codex, agy).
    Plugins {
        #[arg(long)]
        check: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Plugins { check } => {
            let mode = if check { "check" } else { "generate" };
            println!("xtask plugins ({mode}): ready for Phase 1 plugin manifests");
        }
    }
}
