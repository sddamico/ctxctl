mod doctor;
mod hooks;
mod mcp;

use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use ctxctl_app::{AppConfig, CtxApp, SystemClock};
use ctxctl_domain::Harness;

#[derive(Parser)]
#[command(name = "ctxctl", version, about = "Cross-harness self-managed context tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the stdio MCP server (boots without ingesting so alwaysLoad never blocks startup).
    Mcp,
    /// Lifecycle hook entrypoints for Claude Code, Codex, and Antigravity.
    Hook {
        #[command(subcommand)]
        harness: hooks::HookHarness,
    },
    /// Inspect indexed sessions in the local archive registry.
    Inspect {
        /// Output raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete session archive databases and registry rows cleanly.
    Purge {
        #[arg(long, conflicts_with_all = ["older_than", "all"])]
        session: Option<String>,
        #[arg(long, conflicts_with_all = ["session", "all"])]
        older_than: Option<u32>,
        #[arg(long, conflicts_with_all = ["session", "older_than"])]
        all: bool,
    },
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

impl From<HarnessArg> for Harness {
    fn from(h: HarnessArg) -> Self {
        match h {
            HarnessArg::Claude => Harness::Claude,
            HarnessArg::Codex => Harness::Codex,
            HarnessArg::Agy => Harness::Agy,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = AppConfig::from_env();
    let app = match CtxApp::open(config, Arc::new(SystemClock)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("ctxctl: failed to open archive store: {e}");
            return ExitCode::FAILURE;
        }
    };

    let result = match cli.command {
        Command::Mcp => mcp::run_stdio(&app).map_err(|e| e.to_string()),
        Command::Hook { harness } => hooks::run_hook(&app, harness).map_err(|e| e.to_string()),
        Command::Inspect { json } => run_inspect(&app, json),
        Command::Purge {
            session,
            older_than,
            all,
        } => run_purge(&app, session, older_than, all),
        Command::Doctor { harness } => {
            doctor::run_doctor(&app, harness.into());
            Ok(())
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("ctxctl: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_inspect(app: &CtxApp, json_out: bool) -> Result<(), String> {
    let sessions = app.list_sessions().map_err(|e| e.to_string())?;
    if json_out {
        let rows: Vec<_> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "canonical_id": s.canonical_id,
                    "harness": s.harness.as_str(),
                    "transcript_path": s.transcript_path,
                    "started_at": s.started_at,
                    "last_seen_at": s.last_seen_at,
                    "last_meter_turn": s.last_meter_turn,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No indexed sessions yet.");
        return Ok(());
    }
    for s in sessions {
        println!(
            "{}  ({})  turn={}  {}",
            s.canonical_id,
            s.harness.as_str(),
            s.last_meter_turn,
            s.transcript_path.display()
        );
    }
    Ok(())
}

fn run_purge(app: &CtxApp, session: Option<String>, older_than: Option<u32>, all: bool) -> Result<(), String> {
    if let Some(id) = session {
        let removed = app.purge_session(&id).map_err(|e| e.to_string())?;
        println!(
            "{}",
            if removed {
                format!("Purged session {id}")
            } else {
                format!("Session not found: {id}")
            }
        );
        return Ok(());
    }
    if let Some(days) = older_than {
        let n = app.purge_older_than(days).map_err(|e| e.to_string())?;
        println!("Purged {n} session(s) older than {days} days");
        return Ok(());
    }
    if all {
        let n = app.purge_all().map_err(|e| e.to_string())?;
        println!("Purged all {n} session(s)");
        return Ok(());
    }
    Err("specify --session <id>, --older-than <days>, or --all".into())
}
