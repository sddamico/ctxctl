use std::env;
use std::fs;
use std::path::Path;

use ctxctl_domain::Harness;

/// What the user set in each harness about how full a session gets before it compacts.
#[derive(Clone, Copy, Debug, Default)]
pub struct ContextLimits {
    /// `CLAUDE_CODE_MAX_CONTEXT_TOKENS`: the window of a model that Claude Code doesn't
    /// recognize, such as a gateway alias or a local model. It ignores this for the others.
    pub claude_unknown_model_window: Option<u64>,
    /// `CLAUDE_CODE_AUTO_COMPACT_WINDOW`.
    pub claude_compact: Option<u64>,
    /// `model_auto_compact_token_limit` in Codex's `config.toml`.
    pub codex_compact: Option<u64>,
    /// `AGY_CLI_AUTO_COMPACT_OVERRIDE`.
    pub agy_compact: Option<CompactAt>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompactAt {
    Tokens(u64),
    PercentOfWindow(f64),
}

impl ContextLimits {
    /// The smallest compaction window that Claude Code accepts. It raises lower values to this.
    const LEAST_CLAUDE_COMPACT: u64 = 100_000;

    pub(crate) fn load(codex_home: &Path) -> Self {
        let var = |name| env::var(name).ok();
        Self {
            claude_unknown_model_window: var("CLAUDE_CODE_MAX_CONTEXT_TOKENS").and_then(|v| parse_tokens(&v)),
            claude_compact: var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .and_then(|v| parse_tokens(&v))
                .map(|tokens| tokens.max(Self::LEAST_CLAUDE_COMPACT)),
            codex_compact: fs::read_to_string(codex_home.join("config.toml"))
                .ok()
                .and_then(|config| parse_codex_compact(&config)),
            agy_compact: var("AGY_CLI_AUTO_COMPACT_OVERRIDE").and_then(|v| parse_compact_at(&v)),
        }
    }

    /// How full a session gets. `window` is its model's, from the transcript or the catalog.
    pub fn limit(&self, harness: Harness, window: Option<u64>) -> Option<u64> {
        let (window, compact) = match harness {
            Harness::Claude => (window.or(self.claude_unknown_model_window), self.claude_compact),
            Harness::Codex => (window, self.codex_compact),
            Harness::Agy => (window, self.agy_compact.and_then(|at| at.tokens(window))),
        };
        window.into_iter().chain(compact).min()
    }
}

impl CompactAt {
    fn tokens(self, window: Option<u64>) -> Option<u64> {
        match self {
            Self::Tokens(tokens) => Some(tokens),
            Self::PercentOfWindow(percent) => window.map(|w| whole_tokens(w as f64 * percent / 100.0)),
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "part of a token doesn't count, and a float cast stops at the ends of the range"
)]
fn whole_tokens(tokens: f64) -> u64 {
    tokens as u64
}

/// Reads a positive number of tokens, such as `200000`, `200k` or `0.5M`.
fn parse_tokens(value: &str) -> Option<u64> {
    let value = value.trim();
    let (number, unit) = if let Some(thousands) = value.strip_suffix(['k', 'K']) {
        (thousands, 1e3)
    } else if let Some(millions) = value.strip_suffix(['m', 'M']) {
        (millions, 1e6)
    } else {
        (value, 1.0)
    };
    let tokens = number.parse::<f64>().ok()? * unit;
    (tokens.is_finite() && tokens >= 1.0).then(|| whole_tokens(tokens))
}

fn parse_compact_at(value: &str) -> Option<CompactAt> {
    match value.trim().strip_suffix('%') {
        Some(percent) => percent
            .parse()
            .ok()
            .filter(|p| *p > 0.0 && *p <= 100.0)
            .map(CompactAt::PercentOfWindow),
        None => parse_tokens(value).map(CompactAt::Tokens),
    }
}

fn parse_codex_compact(config: &str) -> Option<u64> {
    let config: toml::Table = config.parse().ok()?;
    let limit = config.get("model_auto_compact_token_limit")?.as_integer()?;
    u64::try_from(limit).ok().filter(|&tokens| tokens > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_read_as_the_harnesses_read_them() {
        let cases = [
            ("200000", Some(200_000)),
            (" 200k ", Some(200_000)),
            ("0.5M", Some(500_000)),
            ("0", None),
            ("-5k", None),
            ("k", None),
            ("", None),
            ("inf", None),
            ("many", None),
        ];
        for (value, tokens) in cases {
            assert_eq!(parse_tokens(value), tokens, "{value:?}");
        }
        assert_eq!(parse_compact_at("80%"), Some(CompactAt::PercentOfWindow(80.0)));
        assert_eq!(parse_compact_at("800K"), Some(CompactAt::Tokens(800_000)));
        assert_eq!(parse_compact_at("120%"), None);
    }

    #[test]
    fn only_the_top_level_codex_limit_counts() {
        let nested = "[profiles.small]\nmodel_auto_compact_token_limit = 50000\n";
        assert_eq!(parse_codex_compact(nested), None);
        let both = format!("model_auto_compact_token_limit = 200_000\n{nested}");
        assert_eq!(parse_codex_compact(&both), Some(200_000));
    }

    #[test]
    fn a_session_is_full_where_its_own_harness_compacts_or_at_the_model_s_window() {
        let limits = ContextLimits {
            claude_unknown_model_window: Some(262_144),
            claude_compact: Some(400_000),
            codex_compact: Some(200_000),
            agy_compact: Some(CompactAt::PercentOfWindow(80.0)),
        };
        let cases = [
            (Harness::Claude, None, Some(262_144)),
            (Harness::Claude, Some(1_000_000), Some(400_000)),
            (Harness::Codex, Some(475_000), Some(200_000)),
            (Harness::Codex, Some(186_777), Some(186_777)),
            (Harness::Agy, Some(1_000_000), Some(800_000)),
            (Harness::Agy, None, None),
        ];
        for (harness, window, limit) in cases {
            assert_eq!(limits.limit(harness, window), limit, "{harness:?} {window:?}");
        }
        for harness in [Harness::Claude, Harness::Codex, Harness::Agy] {
            assert_eq!(ContextLimits::default().limit(harness, Some(475_000)), Some(475_000));
        }
    }
}
