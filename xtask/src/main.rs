use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::json;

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

fn main() -> ExitCode {
    let cli = Cli::parse();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives under workspace root")
        .to_path_buf();

    match cli.command {
        Command::Plugins { check } => match run_plugins(&root, check) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("xtask plugins: {msg}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run_plugins(root: &Path, check: bool) -> Result<(), String> {
    let files = build_plugin_files();
    let mut drifted = Vec::new();

    for (rel, expected) in &files {
        let abs = root.join(rel);
        if check {
            match fs::read_to_string(&abs) {
                Ok(actual) if actual == *expected => {}
                Ok(_) => drifted.push(format!("{rel} (content differs)")),
                Err(_) => drifted.push(format!("{rel} (missing)")),
            }
        } else {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            fs::write(&abs, expected).map_err(|e| format!("write {}: {e}", abs.display()))?;
        }
    }

    if check {
        if drifted.is_empty() {
            println!("xtask plugins --check: all {} files up to date", files.len());
            Ok(())
        } else {
            Err(format!(
                "generated plugin files are out of date (run `cargo run -p xtask -- plugins`):\n  - {}",
                drifted.join("\n  - ")
            ))
        }
    } else {
        println!(
            "xtask plugins: generated {} files under plugins/{{claude,codex,agy}}",
            files.len()
        );
        Ok(())
    }
}

fn build_plugin_files() -> BTreeMap<&'static str, String> {
    let mut files = BTreeMap::new();
    let version = env!("CARGO_PKG_VERSION");

    // --- Claude Code plugin tree ---
    files.insert(
        "plugins/claude/.claude-plugin/plugin.json",
        pretty(&json!({
            "name": "ctxctl",
            "version": version,
            "description": "Self-managed context inspection, archive search, and post-compaction recall for Claude Code",
            "author": { "name": "Stephen D'Amico" },
            "license": "MIT",
            "hooks": "./hooks/hooks.json"
        })),
    );
    files.insert(
        "plugins/claude/.mcp.json",
        pretty(&json!({
            "mcpServers": {
                "ctxctl": {
                    "command": "ctxctl",
                    "args": ["mcp"],
                    "alwaysLoad": true
                }
            }
        })),
    );
    files.insert(
        "plugins/claude/hooks/hooks.json",
        pretty(&json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "mcp__ctxctl__.*",
                    "hooks": [{ "type": "command", "command": "ctxctl hook claude pre-tool-use", "timeout": 5 }]
                }],
                "PostToolBatch": [{
                    "hooks": [{ "type": "command", "command": "ctxctl hook claude post-tool-batch", "timeout": 5 }]
                }],
                "UserPromptSubmit": [{
                    "hooks": [{ "type": "command", "command": "ctxctl hook claude user-prompt-submit", "timeout": 5 }]
                }],
                "PreCompact": [{
                    "hooks": [{ "type": "command", "command": "ctxctl hook claude pre-compact", "timeout": 15 }]
                }],
                "SessionStart": [{
                    "hooks": [{ "type": "command", "command": "ctxctl hook claude session-start", "timeout": 10 }]
                }]
            }
        })),
    );
    files.insert("plugins/claude/skills/ctxctl/SKILL.md", claude_skill().to_string());

    // --- Codex plugin tree ---
    files.insert(
        "plugins/codex/.codex-plugin/plugin.json",
        pretty(&json!({
            "name": "ctxctl",
            "version": version,
            "description": "Self-managed context inspection, archive search, and post-compaction recall for Codex",
            "hooks": "./hooks/hooks.json",
            "mcpServers": {
                "ctxctl": {
                    "command": "ctxctl",
                    "args": ["mcp"],
                    "env_vars": ["CTXCTL_STATE_DIR", "XDG_STATE_HOME", "CODEX_HOME"]
                }
            }
        })),
    );
    files.insert(
        "plugins/codex/.codex-plugin/hooks/hooks.json",
        pretty(&json!({
            "hooks": {
                "UserPromptSubmit": [{
                    "hooks": [{ "type": "command", "command": "ctxctl hook codex user-prompt-submit", "timeout": 5 }]
                }],
                "SessionStart": [{
                    "hooks": [{ "type": "command", "command": "ctxctl hook codex session-start", "timeout": 10 }]
                }]
            }
        })),
    );
    files.insert("plugins/codex/skills/ctxctl/SKILL.md", codex_skill().to_string());

    // --- Antigravity (agy) plugin tree ---
    files.insert(
        "plugins/agy/plugin.json",
        pretty(&json!({
            "name": "ctxctl",
            "version": version,
            "description": "Session context inspection and post-compaction archive search for Antigravity"
        })),
    );
    files.insert(
        "plugins/agy/mcp_config.json",
        pretty(&json!({
            "mcpServers": {
                "ctxctl": {
                    "command": "ctxctl",
                    "args": ["mcp"]
                }
            }
        })),
    );
    files.insert(
        "plugins/agy/hooks.json",
        pretty(&json!({
            "ctxctl-meter": {
                "PreInvocation": [{
                    "type": "command",
                    "command": "ctxctl hook agy pre-invocation",
                    "timeout": 5
                }]
            }
        })),
    );
    files.insert("plugins/agy/skills/ctxctl/SKILL.md", agy_skill().to_string());

    files
}

fn pretty(v: &serde_json::Value) -> String {
    let mut s = serde_json::to_string_pretty(v).expect("valid json");
    s.push('\n');
    s
}

fn claude_skill() -> &'static str {
    "---\n\
name: ctxctl\n\
description: Inspect context usage, search earlier or compacted turns, and read archived events in this Claude Code session.\n\
---\n\
\n\
# ctxctl\n\
\n\
A factual `[ctx]` meter shows your last observed turn count, context size, cumulative tokens, cache read rate, and estimated API-equivalent cost.\n\
\n\
You have three read-only archive tools for this session:\n\
- `context_inspect`: view context usage, compaction count, heaviest events, or your session Artifact Trail + shared Workspace Snapshot\n\
- `context_search`: search earlier or compacted events (`mode: \"literal\"` for exact paths/SHAs/identifiers, `mode: \"fts\"` for keywords)\n\
- `context_read`: retrieve a paginated slice of any archived event by `event_seq`\n\
\n\
Earlier turns remain searchable after compaction — look up exact paths, decisions, or outputs instead of guessing.\n"
}

fn codex_skill() -> &'static str {
    "---\n\
name: ctxctl\n\
description: Inspect context usage, search earlier or compacted turns, and read archived events in this Codex thread.\n\
---\n\
\n\
# ctxctl\n\
\n\
A factual `[ctx]` meter on prompt boundaries shows your last observed turn count, context size, cumulative tokens, cache read rate, and estimated API-equivalent cost.\n\
\n\
You have three read-only archive tools for this thread:\n\
- `context_inspect`: view context usage, compaction count, heaviest events, or your thread Artifact Trail + shared Workspace Snapshot\n\
- `context_search`: search earlier or compacted events (`mode: \"literal\"` for exact paths/SHAs/identifiers, `mode: \"fts\"` for keywords)\n\
- `context_read`: retrieve a paginated slice of any archived event by `event_seq`\n\
\n\
Earlier turns remain searchable after compaction — look up exact paths, decisions, or outputs instead of guessing.\n"
}

fn agy_skill() -> &'static str {
    "---\n\
name: ctxctl\n\
description: Inspect context usage, search earlier or compacted steps, and read archived events in this Antigravity conversation.\n\
---\n\
\n\
# ctxctl\n\
\n\
You have three read-only archive tools for this conversation:\n\
- `context_inspect`: view last observed token usage, heaviest steps, or your conversation Artifact Trail\n\
- `context_search`: search earlier or compacted steps (`mode: \"literal\"` for exact paths/SHAs/identifiers, `mode: \"fts\"` for keywords)\n\
- `context_read`: retrieve a paginated slice of any archived step by `event_seq`\n\
\n\
Earlier steps remain searchable in `transcript_full.jsonl` even after `/compact` or auto-compaction — look up exact paths, decisions, or outputs instead of guessing.\n"
}
