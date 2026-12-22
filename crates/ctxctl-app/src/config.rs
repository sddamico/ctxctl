use std::env;
use std::path::PathBuf;

use ctxctl_domain::PolicyLimits;

/// The limits that the environment of a Claude Code session sets, by Claude Code's own rules.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClaudeLimits {
    /// `CLAUDE_CODE_MAX_CONTEXT_TOKENS`: the window of a model that Claude Code doesn't
    /// recognize, such as a gateway alias or a local model. It ignores this for the others.
    pub unknown_model_window: Option<u64>,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`: where any model compacts, at most its window.
    pub compact_window: Option<u64>,
}

impl ClaudeLimits {
    /// The smallest compaction window that Claude Code accepts. It raises lower values to this.
    const LEAST_COMPACT_WINDOW: u64 = 100_000;

    fn from_env() -> Self {
        let tokens = |name| env::var(name).ok().and_then(|v| parse_tokens(&v));
        Self {
            unknown_model_window: tokens("CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            compact_window: tokens("CLAUDE_CODE_AUTO_COMPACT_WINDOW").map(|n| n.max(Self::LEAST_COMPACT_WINDOW)),
        }
    }

    /// How full the context of a model gets, whose window is `known` if the catalog has it.
    pub fn limit(&self, known: Option<u64>) -> Option<u64> {
        let window = known.or(self.unknown_model_window);
        window.into_iter().chain(self.compact_window).min()
    }
}

/// Reads a positive number of tokens, such as `200000`, `200k` or `1M`.
fn parse_tokens(value: &str) -> Option<u64> {
    let value = value.trim();
    let (number, unit) = match value.char_indices().last()? {
        (at, 'k' | 'K') => (&value[..at], 1_000),
        (at, 'm' | 'M') => (&value[..at], 1_000_000),
        _ => (value, 1),
    };
    number.parse::<u64>().ok()?.checked_mul(unit).filter(|&n| n > 0)
}

/// Centralized startup configuration — env vars are read once here and injected downward.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub state_dir: PathBuf,
    pub claude_config_dir: PathBuf,
    pub codex_home: PathBuf,
    pub agy_data_dir: PathBuf,
    pub claude_limits: ClaudeLimits,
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

        Self {
            state_dir,
            claude_config_dir,
            codex_home,
            agy_data_dir,
            claude_limits: ClaudeLimits::from_env(),
            limits: PolicyLimits::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_read_as_claude_code_reads_them() {
        let cases = [
            ("200000", Some(200_000)),
            (" 200k ", Some(200_000)),
            ("1M", Some(1_000_000)),
            ("0", None),
            ("k", None),
            ("", None),
            ("many", None),
        ];
        for (value, tokens) in cases {
            assert_eq!(parse_tokens(value), tokens, "{value:?}");
        }
    }

    #[test]
    fn a_session_is_full_at_its_compaction_window_or_the_model_s() {
        let limit = |unknown_model_window, compact_window, known| {
            ClaudeLimits {
                unknown_model_window,
                compact_window,
            }
            .limit(known)
        };
        let (local, opus) = (Some(262_144), Some(1_000_000));
        assert_eq!(limit(local, None, None), local);
        assert_eq!(limit(local, None, opus), opus);
        assert_eq!(limit(local, Some(200_000), None), Some(200_000));
        assert_eq!(limit(local, Some(400_000), None), local);
        assert_eq!(limit(None, Some(400_000), opus), Some(400_000));
        assert_eq!(limit(None, None, None), None);
    }
}
