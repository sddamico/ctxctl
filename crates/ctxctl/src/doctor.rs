use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use ctxctl_app::CtxApp;
use ctxctl_domain::Harness;
use serde_json::Value;

pub fn run_doctor(app: &CtxApp, harness: Harness) {
    println!("ctxctl doctor ({})", harness.as_str());
    check_state_permissions(app.config().state_dir.as_path());

    match harness {
        Harness::Claude => check_claude(app),
        Harness::Codex => check_codex(app),
        Harness::Agy => check_agy(app),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "doctor looks at the machine itself; `ctxctl-app` has no use case for it"
)]
fn check_state_permissions(state_dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(meta) = fs::metadata(state_dir) {
            let mode = meta.permissions().mode() & 0o777;
            if mode == 0o700 {
                println!("  [ok] state dir permissions: 0700 ({})", state_dir.display());
            } else {
                println!(
                    "  [warn] state dir mode is {:04o}, expected 0700 ({})",
                    mode,
                    state_dir.display()
                );
            }
        }
        let reg = state_dir.join("registry.db");
        if let Ok(meta) = fs::metadata(&reg) {
            let mode = meta.permissions().mode() & 0o777;
            if mode == 0o600 {
                println!("  [ok] registry.db permissions: 0600");
            } else {
                println!("  [warn] registry.db mode is {:04o}, expected 0600", mode);
            }
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "doctor looks at the machine itself; `ctxctl-app` has no use case for it"
)]
fn check_claude(app: &CtxApp) {
    check_binary("claude");
    let settings_path = app.config().claude_config_dir.join("settings.json");
    if let Ok(raw) = fs::read_to_string(&settings_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
    {
        let tool_search = val
            .get("env")
            .and_then(|e| e.get("ENABLE_TOOL_SEARCH"))
            .and_then(Value::as_str);
        if tool_search == Some("true") {
            println!("  [ok] ENABLE_TOOL_SEARCH=true (use alwaysLoad: true in Claude .mcp.json)");
        } else {
            println!("  [info] ENABLE_TOOL_SEARCH is {:?}", tool_search);
        }
        if val.get("env").and_then(|e| e.get("ANTHROPIC_BASE_URL")).is_some() {
            println!(
                "  [warn] ANTHROPIC_BASE_URL set in settings.json — this disables Remote Control (claude-rc.service)"
            );
        } else {
            println!("  [ok] ANTHROPIC_BASE_URL not set globally in settings.json");
        }
    } else {
        println!("  [warn] could not read {}", settings_path.display());
    }
    if env::var_os("ANTHROPIC_BASE_URL").is_some() {
        println!("  [info] ANTHROPIC_BASE_URL is set in current shell environment");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "doctor looks at the machine itself; `ctxctl-app` has no use case for it"
)]
fn check_codex(app: &CtxApp) {
    check_binary("codex");
    let cfg_path = app.config().codex_home.join("config.toml");
    if let Ok(raw) = fs::read_to_string(&cfg_path) {
        if raw.contains("ctxctl") {
            println!("  [ok] ctxctl referenced in {}", cfg_path.display());
        } else {
            println!("  [info] ctxctl not yet installed in {}", cfg_path.display());
        }
        if raw.contains("hooks") {
            println!("  [ok] hook trust entries present in config.toml (run /hooks in Codex after installing)");
        }
    } else {
        println!("  [warn] could not read {}", cfg_path.display());
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "doctor looks at the machine itself; `ctxctl-app` has no use case for it"
)]
fn check_agy(app: &CtxApp) {
    check_binary("agy");
    let plugin_dir = app
        .config()
        .agy_data_dir
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("config/plugins/ctxctl");
    let mcp_cfg = plugin_dir.join("mcp_config.json");
    let hooks_cfg = plugin_dir.join("hooks.json");
    if mcp_cfg.exists() && hooks_cfg.exists() {
        println!("  [ok] agy plugin manifests present at {}", plugin_dir.display());
    } else {
        println!(
            "  [info] agy plugin not yet installed at {} (install plugin/ with `agy plugin install`)",
            plugin_dir.display()
        );
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "doctor looks at the machine itself; `ctxctl-app` has no use case for it"
)]
fn check_binary(name: &str) {
    match Command::new(name).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
            println!("  [ok] {name}: {ver}");
        }
        _ => println!("  [warn] `{name}` binary not found on PATH"),
    }
}
