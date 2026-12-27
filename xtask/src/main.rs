mod compare;
mod layers;

use std::collections::BTreeMap;
use std::fmt::Display;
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
    /// Generate or verify the unified multi-harness plugin tree and marketplace manifest.
    Plugins {
        #[arg(long)]
        check: bool,
    },
    /// Check what each crate depends on, and generate or verify the list of std's functions and the crates' `clippy.toml` files.
    Layers {
        #[arg(long)]
        check: bool,
    },
    /// Index every local transcript and every input in `tests/golden/` with two ctxctl builds and report what
    /// differs, with transcript text masked.
    Compare {
        /// The ctxctl binary to compare against, such as the last release.
        old: PathBuf,
        /// The other binary. Without it, builds this checkout.
        new: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));

    let (name, result) = match cli.command {
        Command::Plugins { check } => ("plugins", run_plugins(&root, check)),
        Command::Layers { check } => ("layers", layers::run(&root, check)),
        Command::Compare { old, new } => ("compare", compare::run(&root, &old, new)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("xtask {name}: {msg}");
            ExitCode::FAILURE
        }
    }
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// What README.md calls ctxctl where it says which release to install.
const README_PIN: &str = "\"github:sddamico/ctxctl\" = ";

fn run_plugins(root: &Path, check: bool) -> Result<(), String> {
    let files = build_plugin_files();
    write_or_check(root, &files, check, "plugins")?;
    if check {
        let readme = fs::read_to_string(root.join("README.md")).map_err(|e| format!("README.md: {e}"))?;
        check_readme_pin(&readme)?;
        println!("xtask plugins --check: all {} files up to date", files.len());
    } else {
        println!(
            "xtask plugins: generated {} files under .claude-plugin/ and plugin/",
            files.len()
        );
    }
    Ok(())
}

fn check_readme_pin(readme: &str) -> Result<(), String> {
    let pin = format!("{README_PIN}\"{VERSION}\"");
    let pins: Vec<&str> = readme.lines().filter(|line| line.starts_with(README_PIN)).collect();
    if pins == [pin.as_str()] {
        Ok(())
    } else {
        Err(format!(
            "README.md should install this version, with `{pin}`, but has {pins:?}"
        ))
    }
}

/// Writes the files that `command` generates, or lists those that differ from what is on disk.
fn write_or_check<P: AsRef<Path> + Display>(
    root: &Path,
    files: &BTreeMap<P, String>,
    check: bool,
    command: &str,
) -> Result<(), String> {
    let mut drifted = Vec::new();
    for (rel, expected) in files {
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
    if drifted.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "generated files are out of date (run `cargo run -p xtask -- {command}`):\n    - {}",
            drifted.join("\n    - ")
        ))
    }
}

fn build_plugin_files() -> BTreeMap<&'static str, String> {
    let mut files = BTreeMap::new();
    let version = VERSION;
    let description = "Cross-harness context metering, session Artifact Trail, and post-compaction archive search for Claude Code, Codex, and Antigravity";
    let repo = "https://github.com/sddamico/ctxctl";
    let author = json!({
        "name": "Stephen D'Amico",
        "url": "https://github.com/sddamico"
    });
    let keywords = json!(["context", "compaction", "mcp", "claude-code", "codex", "antigravity"]);

    // --- Marketplace manifest (consumed by Claude Code and Codex) ---
    files.insert(
        ".claude-plugin/marketplace.json",
        pretty(&json!({
            "name": "ctxctl",
            "description": description,
            "owner": author,
            "plugins": [
                {
                    "name": "ctxctl",
                    "source": "./plugin",
                    "version": version,
                    "description": description
                }
            ]
        })),
    );

    // --- Claude Code plugin manifest, MCP config, and hooks ---
    files.insert(
        "plugin/.claude-plugin/plugin.json",
        pretty(&json!({
            "name": "ctxctl",
            "version": version,
            "description": description,
            "author": author,
            "homepage": repo,
            "repository": repo,
            "license": "MIT",
            "keywords": keywords,
            "skills": "./skills/",
            "hooks": "./hooks/hooks.json"
        })),
    );
    files.insert(
        "plugin/.mcp.json",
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
        "plugin/hooks/hooks.json",
        pretty(&json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "mcp__(plugin_ctxctl_)?ctxctl__.*",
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

    // --- Codex plugin manifest and hooks ---
    files.insert(
        "plugin/.codex-plugin/plugin.json",
        pretty(&json!({
            "name": "ctxctl",
            "version": version,
            "description": description,
            "author": author,
            "homepage": repo,
            "repository": repo,
            "license": "MIT",
            "keywords": keywords,
            "skills": "./skills/",
            "hooks": "./codex/hooks.json",
            "interface": {
                "capabilities": ["Skills", "MCP"],
                "category": "Developer Tools",
                "defaultPrompt": [
                    "Inspect my current session context usage and Artifact Trail.",
                    "Search earlier compacted turns in this session for the exact file path."
                ],
                "developerName": "Stephen D'Amico",
                "displayName": "ctxctl",
                "longDescription": description,
                "shortDescription": "Session context meter and post-compaction archive search",
                "websiteURL": repo
            },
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
        "plugin/codex/hooks.json",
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

    // --- Antigravity (agy) plugin manifest, MCP config, and turn-boundary meter hook ---
    files.insert(
        "plugin/.antigravity-plugin/plugin.json",
        pretty(&json!({
            "name": "ctxctl",
            "version": version,
            "displayName": "ctxctl",
            "description": description,
            "author": author,
            "homepage": repo,
            "repository": repo,
            "license": "MIT",
            "keywords": keywords
        })),
    );
    files.insert(
        "plugin/mcp_config.json",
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
        "plugin/hooks.json",
        pretty(&json!({
            "ctxctl-meter": {
                "enabled": true,
                "PreInvocation": [{
                    "type": "command",
                    "command": "ctxctl hook agy pre-invocation",
                    "timeout": 5
                }]
            }
        })),
    );

    // --- Shared cross-harness skill ---
    files.insert("plugin/skills/ctxctl/SKILL.md", unified_skill().to_string());

    files
}

fn pretty(v: &serde_json::Value) -> String {
    format!("{v:#}\n")
}

fn unified_skill() -> &'static str {
    "---\n\
name: ctxctl\n\
description: Inspect context usage, search earlier or compacted turns, and read archived events in this session.\n\
---\n\
\n\
# ctxctl\n\
\n\
Use these read-only archive tools to inspect session context or recover exact details dropped by compaction:\n\
- `context_inspect`: view last observed context usage, compaction count, and by `detail` the heaviest events (`\"largest\"`), the session's events in order from its first (`\"turns\"`), the rows that ctxctl couldn't read (`\"summary\"`), or the session's Artifact Trail + shared Workspace Snapshot (`\"trail\"`). `trail_omitted` counts the earlier entries that a long trail leaves out; find them with `context_search`\n\
- `context_search`: search earlier or compacted events (`mode: \"literal\"`, the default, for exact paths/ticket keys/SHAs, `\"fts\"` for keywords). `hits_omitted` counts hits that didn't fit; narrow the query to see them\n\
- `context_read`: retrieve a slice of any archived event by `event_seq`. A page can be shorter than `max_chars`; pass its `next_cursor` as `cursor` to read on\n\
\n\
Earlier turns remain searchable after compaction — look up exact paths, identifiers, decisions, or tool outputs instead of guessing.\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_readme_installs_the_version_that_the_plugins_name() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let readme = fs::read_to_string(root.join("README.md")).unwrap();
        assert_eq!(check_readme_pin(&readme), Ok(()));

        for wrong in [readme.replace(VERSION, "0.0.1"), readme.replace(README_PIN, "ctxctl")] {
            let refused = check_readme_pin(&wrong).unwrap_err();
            assert!(refused.contains(VERSION), "{refused}");
        }
    }

    #[test]
    fn the_checks_that_the_guide_names_exist() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let guide = fs::read_to_string(root.join("AGENTS.md")).unwrap();
        let (_, table) = guide.split_once("What fails when a rule is broken").unwrap();
        let (table, _) = table.split_once("\n## ").unwrap();
        let is_function = |name: &&str| {
            name.starts_with(|c: char| c.is_ascii_lowercase())
                && name.contains('_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        let named: Vec<&str> = table.split('`').skip(1).step_by(2).filter(is_function).collect();
        assert!(!named.is_empty());

        let mut code = String::new();
        let mut unread = vec![root.join("crates"), root.join("xtask")];
        while let Some(path) = unread.pop() {
            if path.is_dir() {
                unread.extend(fs::read_dir(path).unwrap().map(|entry| entry.unwrap().path()));
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                code += &fs::read_to_string(path).unwrap();
            }
        }
        let gone: Vec<&str> = named
            .into_iter()
            .filter(|name| !code.contains(&format!("fn {name}(")))
            .collect();
        assert_eq!(gone, [""; 0], "AGENTS.md names these, and no code has them");
    }

    #[test]
    fn codex_reads_the_whole_guide() {
        // Codex's default `project_doc_max_bytes`. It drops the rest without a word.
        const READ_BYTES: usize = 32 * 1024;
        let guide = Path::new(env!("CARGO_MANIFEST_DIR")).join("../AGENTS.md");
        let bytes = fs::read(guide).unwrap().len();
        assert!(
            bytes <= READ_BYTES,
            "AGENTS.md has {bytes} bytes, and Codex reads {READ_BYTES}"
        );
    }
}
