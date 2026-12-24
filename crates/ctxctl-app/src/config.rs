use std::env;
use std::path::{Path, PathBuf};

use ctxctl_domain::PolicyLimits;

use crate::context_limits::ContextLimits;

/// Centralized startup configuration — env vars are read once here and injected downward.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub state_dir: PathBuf,
    pub claude_config_dir: PathBuf,
    pub codex_home: PathBuf,
    pub agy_data_dir: PathBuf,
    /// Whether to show the meter in Antigravity.
    pub agy_meter: bool,
    pub context_limits: ContextLimits,
    pub limits: PolicyLimits,
}

impl AppConfig {
    #[expect(clippy::disallowed_methods, reason = "this is where the environment is read")]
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

        let context_limits = ContextLimits::load(&claude_config_dir, &codex_home);

        Self {
            state_dir,
            claude_config_dir,
            codex_home,
            agy_data_dir,
            agy_meter: env::var("CTXCTL_AGY_METER").as_deref() != Ok("0"),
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
            agy_meter: true,
            context_limits: ContextLimits::default(),
            limits: PolicyLimits::default(),
        }
    }
}
