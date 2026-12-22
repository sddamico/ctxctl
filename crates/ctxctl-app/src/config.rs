use std::env;
use std::path::PathBuf;

use ctxctl_domain::PolicyLimits;

/// Centralized startup configuration — env vars are read once here and injected downward.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub state_dir: PathBuf,
    pub claude_config_dir: PathBuf,
    pub codex_home: PathBuf,
    pub agy_data_dir: PathBuf,
    /// The window that Claude Code assumes for a model it doesn't recognize, such as a
    /// gateway alias or a local model.
    pub claude_unknown_model_window: Option<u64>,
    pub limits: PolicyLimits,
}

impl AppConfig {
    pub fn from_env() -> Self {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));

        let state_dir = env::var_os("CTXCTL_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("XDG_STATE_HOME")
                    .filter(|v| !v.is_empty())
                    .map(|v| PathBuf::from(v).join("ctxctl"))
            })
            .unwrap_or_else(|| home.join(".local/state/ctxctl"));

        let claude_config_dir = env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));

        let codex_home = env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));

        let agy_data_dir = env::var_os("ANTIGRAVITY_APP_DATA_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".gemini/antigravity-cli"));

        let claude_unknown_model_window = env::var("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&tokens| tokens > 0);

        Self {
            state_dir,
            claude_config_dir,
            codex_home,
            agy_data_dir,
            claude_unknown_model_window,
            limits: PolicyLimits::default(),
        }
    }
}
