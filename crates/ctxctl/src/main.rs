mod doctor;
mod hooks;
mod mcp;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use ctxctl_app::{AppConfig, CtxApp, SystemClock};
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
        /// Lock this MCP instance to one frozen session for Tier 1 replay evaluation.
        #[arg(long, requires_all = ["eval_transcript", "eval_cutoff"])]
        eval_session: Option<String>,
        /// Transcript path paired with --eval-session.
        #[arg(long, requires_all = ["eval_session", "eval_cutoff"])]
        eval_transcript: Option<PathBuf>,
        /// Strict upper-bound EventSeq cutoff enforced on every retrieval call.
        #[arg(long, requires_all = ["eval_session", "eval_transcript"])]
        eval_cutoff: Option<u64>,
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
        Command::Mcp {
            eval_session,
            eval_transcript,
            eval_cutoff,
        } => match (eval_session, eval_transcript, eval_cutoff) {
            (Some(cid), Some(tpath), Some(seq)) => parse_canonical_session_key(&cid).and_then(|key| {
                let lock = mcp::EvalLock {
                    session_key: key,
                    transcript_path: tpath,
                    cutoff: ReadCutoff::At(EventSeq(seq)),
                };
                mcp::run_stdio(&app, Some(&lock)).map_err(|e| e.to_string())
            }),
            _ => mcp::run_stdio(&app, None).map_err(|e| e.to_string()),
        },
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

fn parse_canonical_session_key(cid: &str) -> Result<SessionKey, String> {
    let mut parts = cid.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("claude"), Some(sid), agent) => Ok(SessionKey::Claude {
            session_id: sid.to_string(),
            agent_id: agent.filter(|a| !a.is_empty()).map(str::to_string),
        }),
        (Some("codex"), Some(tid), None) => Ok(SessionKey::Codex {
            thread_id: tid.to_string(),
        }),
        (Some("agy"), Some(cid), None) => Ok(SessionKey::Agy {
            conversation_id: cid.to_string(),
        }),
        _ => Err(format!("invalid canonical session key `{cid}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_canonical_id_names_the_session_it_came_from() {
        let claude = |agent_id: Option<&str>| SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: agent_id.map(str::to_string),
        };
        for key in [
            claude(None),
            claude(Some("agent-2")),
            SessionKey::Codex { thread_id: "t1".into() },
            SessionKey::Agy {
                conversation_id: "c1".into(),
            },
        ] {
            assert_eq!(parse_canonical_session_key(&key.canonical_id()), Ok(key));
        }
    }
}
