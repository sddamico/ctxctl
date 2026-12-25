mod doctor;
mod hooks;
mod mcp;

use std::env;
use std::error::Error;
use std::iter::successors;
use std::path::PathBuf;
use std::process::{self, ExitCode};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use ctxctl_app::{AppConfig, CtxApp, PinnedSession, SystemClock};
use ctxctl_domain::{EventSeq, Harness, ReadCutoff, SessionKey};

#[derive(Parser)]
#[command(name = "ctxctl", version, about = "Cross-harness self-managed context tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the stdio MCP server (boots without ingesting so alwaysLoad never blocks startup).
    Mcp {
        #[command(flatten)]
        pin: Option<PinArgs>,
    },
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
    /// Check the archive's permissions, the harness and its ctxctl plugin. Exits 1 if a check fails.
    Doctor {
        #[arg(value_enum)]
        harness: HarnessArg,
    },
}

/// Pins the server to one session, so that `ctxctl-eval` and `xtask compare` can replay it. `compare`
/// passes the first three to released binaries, so their names and meaning can't change.
#[derive(clap::Args)]
struct PinArgs {
    /// The session's canonical ID. Clap would require it of a server that isn't pinned too, but once any
    /// of these flags is given it reports the ones that are missing.
    #[arg(long, hide = true, required = false)]
    eval_session: SessionKey,
    #[arg(long, hide = true, required = false)]
    eval_transcript: PathBuf,
    /// The last event that any call may see. Without it, all of them.
    #[arg(long, hide = true)]
    eval_cutoff: Option<u64>,
    /// The harness that reads the results, when it isn't the session's own.
    #[arg(long, hide = true)]
    eval_reader: Option<HarnessArg>,
}

impl From<PinArgs> for PinnedSession {
    fn from(args: PinArgs) -> Self {
        Self {
            key: args.eval_session,
            transcript_path: args.eval_transcript,
            cutoff: args
                .eval_cutoff
                .map_or(ReadCutoff::Live, |seq| ReadCutoff::At(EventSeq(seq))),
            reader: args.eval_reader.map(Harness::from),
        }
    }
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
    let cli = Cli::try_parse().unwrap_or_else(|err| {
        // Clap exits 2 on a usage error, which tells a harness to block the prompt or tool call. A plugin
        // newer than this binary can name an event it doesn't know.
        if err.use_stderr() && env::args_os().nth(1).is_some_and(|command| command == "hook") {
            eprint!("ctxctl: {err}");
            println!("{{}}");
            process::exit(0);
        }
        err.exit()
    });
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("ctxctl: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<(), String> {
    let config = AppConfig::from_env();
    // Doctor doesn't open the archive, because that repairs the permissions it reports.
    let open = |config| CtxApp::open(config, Arc::new(SystemClock)).map_err(|e| with_causes(&e));
    match command {
        Command::Mcp { pin } => {
            let binding = pin.map_or(mcp::Binding::PerCall, |args| {
                mcp::Binding::Pinned(PinnedSession::from(args))
            });
            mcp::run_stdio(&open(config)?, &binding).map_err(|e| e.to_string())
        }
        Command::Hook { harness } => {
            hooks::run_hook(open(config), harness);
            Ok(())
        }
        Command::Inspect { json } => run_inspect(&open(config)?, json),
        Command::Purge {
            session,
            older_than,
            all,
        } => run_purge(&open(config)?, session, older_than, all),
        Command::Doctor { harness } => doctor::run_doctor(&config, harness.into()),
    }
}

/// An error and what caused it, for stderr.
fn with_causes(err: &(dyn Error + 'static)) -> String {
    let chain: Vec<String> = successors(Some(err), |&err| err.source())
        .map(ToString::to_string)
        .collect();
    chain.join(": ")
}

fn run_inspect(app: &CtxApp, json_out: bool) -> Result<(), String> {
    let sessions = app.list_sessions().map_err(|e| with_causes(&e))?;
    for s in &sessions {
        if let Err(err) = &s.skipped {
            eprintln!("ctxctl: {}: {}", s.canonical_id, with_causes(err));
        }
    }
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
                    "skipped_rows": s.skipped.as_ref().ok().and_then(Option::as_ref),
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
        print!(
            "{}  ({})  turn={}",
            s.canonical_id,
            s.harness.as_str(),
            s.last_meter_turn
        );
        if let Ok(Some(skipped)) = s.skipped {
            print!(
                "  unrecognized={}  invalid={}",
                skipped.all_unrecognized(),
                skipped.invalid
            );
        }
        println!("  {}", s.transcript_path.display());
    }
    Ok(())
}

fn run_purge(app: &CtxApp, session: Option<String>, older_than: Option<u32>, all: bool) -> Result<(), String> {
    if let Some(id) = session {
        let removed = app.purge_session(&id).map_err(|e| with_causes(&e))?;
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
        let n = app.purge_older_than(days).map_err(|e| with_causes(&e))?;
        println!("Purged {n} session(s) older than {days} days");
        return Ok(());
    }
    if all {
        let n = app.purge_all().map_err(|e| with_causes(&e))?;
        println!("Purged all {n} session(s)");
        return Ok(());
    }
    Err("specify --session <id>, --older-than <days>, or --all".into())
}
