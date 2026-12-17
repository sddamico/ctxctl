use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "ctxctl", version, about = "Cross-harness self-managed context tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the stdio MCP server.
    Mcp,
    /// Inspect indexed sessions and archive state.
    Inspect,
    /// Diagnose harness plugins, hooks, and permissions.
    Doctor {
        #[arg(value_enum)]
        harness: HarnessArg,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum HarnessArg {
    Claude,
    Codex,
    Agy,
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Mcp => eprintln!("ctxctl mcp: not yet implemented (Phase 1)"),
        Command::Inspect => println!("ctxctl inspect: not yet implemented (Phase 1)"),
        Command::Doctor { harness } => {
            let name = match harness {
                HarnessArg::Claude => "claude",
                HarnessArg::Codex => "codex",
                HarnessArg::Agy => "agy",
            };
            println!("ctxctl doctor {name}: not yet implemented (Phase 1)");
        }
    }
}
