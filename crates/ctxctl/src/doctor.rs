use ctxctl_app::{AppConfig, Finding, SetIn, Severity, diagnose};
use ctxctl_domain::Harness;

/// Prints a line for each finding, and returns an error if one is a failure.
pub fn run_doctor(config: &AppConfig, harness: Harness) -> Result<(), String> {
    println!("ctxctl doctor ({})", harness.as_str());
    let findings = diagnose(config, harness);
    for finding in &findings {
        let label = match finding.severity() {
            Severity::Ok => "ok",
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Fail => "fail",
        };
        println!("  [{label}] {}", describe(finding));
    }
    match findings.iter().filter(|f| f.severity() == Severity::Fail).count() {
        0 => Ok(()),
        1 => Err("1 check failed".into()),
        failed => Err(format!("{failed} checks failed")),
    }
}

/// What was found and, if something is wrong, what to do about it.
fn describe(finding: &Finding) -> String {
    match finding {
        Finding::ArchivePrivate { state_dir } => format!("only you can read the archive in {}", state_dir.display()),
        Finding::NoArchive { state_dir } => format!(
            "there is no archive in {} yet: ctxctl makes it when a harness first runs it",
            state_dir.display()
        ),
        Finding::ArchiveExposed {
            path,
            mode,
            private_mode,
        } => format!(
            "{} is open to other users (mode {mode:04o}): run `chmod {private_mode:o}` on it",
            path.display()
        ),
        Finding::ArchiveUnreadable { path, reason } => {
            format!("could not open {} ({reason}): check who owns it", path.display())
        }
        Finding::HarnessRuns { harness, version } => format!("`{}` runs: {version}", harness.as_str()),
        Finding::HarnessNotFound { harness } => format!(
            "`{}` is not on your PATH: install it, or add its directory to PATH",
            harness.as_str()
        ),
        Finding::HarnessFailed { harness, reason } => format!(
            "`{0} --version` failed ({reason}): run it yourself to see why",
            harness.as_str()
        ),
        Finding::ConfigUnreadable { path, reason } => format!(
            "could not check {} ({reason}): fix the file, then run doctor again",
            path.display()
        ),
        Finding::NoBaseUrl => "ANTHROPIC_BASE_URL is not set in your shell or in Claude Code's settings".into(),
        Finding::BaseUrl { set_in } => format!(
            "ANTHROPIC_BASE_URL is set in {}, which turns off Claude Code's Remote Control: unset it unless you use a \
             gateway",
            place(set_in)
        ),
        Finding::ToolSearch { value, set_in } => format!(
            "ENABLE_TOOL_SEARCH is {value} in {}: the plugin loads ctxctl's tools whatever it is",
            place(set_in)
        ),
        Finding::PluginOn { plugin, path } => format!("the {plugin} plugin is on in {}", path.display()),
        Finding::PluginOff { plugin, path } => {
            format!(
                "the {plugin} plugin is turned off in {}: turn it on there",
                path.display()
            )
        }
        Finding::PluginNotInstalled { plugin, path } => format!(
            "the {plugin} plugin is turned on in {} but not installed: run `claude plugin install {plugin}`",
            path.display()
        ),
        Finding::NoPlugin { harness } => format!(
            "found no ctxctl plugin in {}: see https://github.com/sddamico/ctxctl#install",
            harness.as_str()
        ),
        Finding::OnlyCodexServer { path } => format!(
            "{} sets up ctxctl's MCP server without its plugin, which adds the context meter: see \
             https://github.com/sddamico/ctxctl#install",
            path.display()
        ),
        Finding::CodexHooksTrusted => "you trusted ctxctl's hooks in Codex as they are now".into(),
        Finding::CodexHooksChanged => {
            "Codex does not run ctxctl's hooks, because the plugin changed since you trusted \
                                       them: run `/hooks` in Codex to trust them again"
                .into()
        }
        Finding::CodexHooksUnverified => {
            "you trusted ctxctl's hooks in Codex: `/hooks` there shows whether an update changed them since".into()
        }
        Finding::CodexHooksNotRun { events } => format!(
            "Codex does not run ctxctl's {} hooks: run `/hooks` in Codex to trust them and turn them on",
            events.join(" and ")
        ),
    }
}

fn place(set_in: &SetIn) -> String {
    match set_in {
        SetIn::Environment => "your shell".into(),
        SetIn::File(path) => path.display().to_string(),
    }
}
