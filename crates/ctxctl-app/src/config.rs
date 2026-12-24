use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ctxctl_domain::PolicyLimits;

use crate::context_limits::ContextLimits;

/// Centralized startup configuration — env vars are read once here and injected downward.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub state_dir: PathBuf,
    // The harnesses' directories stay in this crate, which alone knows what is in them.
    pub(crate) claude_config_dir: PathBuf,
    pub(crate) codex_home: PathBuf,
    pub(crate) agy_data_dir: PathBuf,
    /// Where Antigravity keeps its plugins, wherever its data is.
    pub(crate) agy_config_dir: PathBuf,
    /// Whether the shell sets `ANTHROPIC_BASE_URL`. Its value can hold a credential.
    pub(crate) anthropic_base_url: bool,
    /// The shell's `ENABLE_TOOL_SEARCH`.
    pub(crate) enable_tool_search: Option<String>,
    /// Whether to show the meter in Antigravity.
    pub agy_meter: bool,
    pub context_limits: ContextLimits,
    pub limits: PolicyLimits,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let home = var("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));

        let state_dir = var("CTXCTL_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                var("XDG_STATE_HOME")
                    .filter(|v| !v.is_empty())
                    .map(|v| PathBuf::from(v).join("ctxctl"))
            })
            .unwrap_or_else(|| home.join(".local/state/ctxctl"));

        let claude_config_dir = var("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));

        let codex_home = var("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));

        let agy_data_dir = var("ANTIGRAVITY_APP_DATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".gemini/antigravity-cli"));

        let context_limits = ContextLimits::load(&claude_config_dir, &codex_home, current_dir(), var);

        Self {
            state_dir,
            claude_config_dir,
            codex_home,
            agy_data_dir,
            agy_config_dir: home.join(".gemini/config"),
            anthropic_base_url: var("ANTHROPIC_BASE_URL").is_some_and(|v| !v.is_empty()),
            enable_tool_search: var("ENABLE_TOOL_SEARCH").and_then(|v| v.into_string().ok()),
            agy_meter: var("CTXCTL_AGY_METER").is_none_or(|v| v != "0"),
            context_limits,
            limits: PolicyLimits::default(),
        }
    }

    /// Default settings with every directory under `dir`, so that a test sees none of the machine it runs on.
    pub fn rooted_at(dir: &Path) -> Self {
        Self {
            state_dir: dir.join("state"),
            claude_config_dir: dir.join("claude"),
            codex_home: dir.join("codex"),
            agy_data_dir: dir.join("agy"),
            agy_config_dir: dir.join("agy-config"),
            anthropic_base_url: false,
            enable_tool_search: None,
            agy_meter: true,
            context_limits: ContextLimits::default(),
            limits: PolicyLimits::default(),
        }
    }
}

#[expect(clippy::disallowed_methods, reason = "this is where the environment is read")]
fn var(name: &str) -> Option<OsString> {
    env::var_os(name)
}

#[expect(clippy::disallowed_methods, reason = "this is where the working directory is read")]
fn current_dir() -> Option<PathBuf> {
    env::current_dir().ok()
}
