use serde::{Deserialize, Serialize};

/// Harness-normalized token accounting snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub context_tokens: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
}

impl UsageSnapshot {
    /// Claude Code: `input_tokens` excludes cache creation and cache reads (additive).
    pub fn from_claude(input: u64, cache_creation: u64, cache_read: u64, output: u64) -> Self {
        Self {
            context_tokens: input.saturating_add(cache_creation).saturating_add(cache_read),
            input_tokens: input,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_creation,
            output_tokens: output,
        }
    }

    /// Codex: `input_tokens` already includes `cached_input_tokens`.
    pub fn from_codex(input_total: u64, cached_input: u64, output: u64) -> Self {
        let uncached = input_total.saturating_sub(cached_input);
        Self {
            context_tokens: input_total,
            input_tokens: uncached,
            cache_read_tokens: cached_input,
            cache_write_tokens: 0,
            output_tokens: output,
        }
    }

    /// Antigravity (`agy`): empirically verified additive (`input_tokens` is uncached input).
    pub fn from_agy(input_uncached: u64, cache_read: u64, output: u64) -> Self {
        Self {
            context_tokens: input_uncached.saturating_add(cache_read),
            input_tokens: input_uncached,
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
            output_tokens: output,
        }
    }

    pub fn cache_hit_percent(&self) -> Option<u64> {
        let denom = self
            .input_tokens
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.cache_read_tokens);
        self.cache_read_tokens.saturating_mul(100).checked_div(denom)
    }

    pub fn add_cumulative(&mut self, turn: UsageSnapshot) {
        *self = self.combine(turn, u64::saturating_add);
    }

    fn combine(self, other: Self, op: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            context_tokens: other.context_tokens,
            input_tokens: op(self.input_tokens, other.input_tokens),
            cache_read_tokens: op(self.cache_read_tokens, other.cache_read_tokens),
            cache_write_tokens: op(self.cache_write_tokens, other.cache_write_tokens),
            output_tokens: op(self.output_tokens, other.output_tokens),
        }
    }
}

/// Usage that a transcript row reports for one model reply. Several rows can report the same reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyUsage {
    pub reply_id: String,
    pub usage: UsageSnapshot,
}

/// A session's usage so far. One model reply is one turn, however many rows report it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub turns: u32,
    pub cumulative: UsageSnapshot,
    last: Option<ReplyUsage>,
}

impl SessionUsage {
    pub fn last(&self) -> Option<UsageSnapshot> {
        self.last.as_ref().map(|reply| reply.usage)
    }

    pub fn record(&mut self, reply: ReplyUsage) {
        match &self.last {
            Some(last) if last.reply_id == reply.reply_id => {
                self.cumulative = self.cumulative.combine(last.usage, u64::saturating_sub);
            }
            _ => self.turns = self.turns.saturating_add(1),
        }
        self.cumulative.add_cumulative(reply.usage);
        self.last = Some(reply);
    }
}

/// Pricing and context window metadata for a known model family (USD per million tokens).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelSpec {
    pub context_window: u64,
    pub input_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
    pub output_per_m: f64,
}

impl ModelSpec {
    pub fn estimate_cost_usd(&self, usage: UsageSnapshot) -> f64 {
        let m = 1_000_000.0;
        (usage.input_tokens as f64 * self.input_per_m
            + usage.cache_read_tokens as f64 * self.cache_read_per_m
            + usage.cache_write_tokens as f64 * self.cache_write_per_m
            + usage.output_tokens as f64 * self.output_per_m)
            / m
    }
}

const fn spec(context_window: u64, input: f64, cache_read: f64, cache_write: f64, output: f64) -> ModelSpec {
    ModelSpec {
        context_window,
        input_per_m: input,
        cache_read_per_m: cache_read,
        cache_write_per_m: cache_write,
        output_per_m: output,
    }
}

// Standard-tier list prices for the shortest prompts. Cache writes are the 1-hour rate for Claude and
// the 30-minute rate for GPT. Sources:
// https://platform.claude.com/docs/en/about-claude/pricing
// https://developers.openai.com/api/docs/pricing
// https://developers.openai.com/codex/models (GPT windows are Codex's defaults, also in its models_cache.json)
// https://aistudio.google.com/docs/pricing
const FABLE_5_2: ModelSpec = spec(1_000_000, 8.0, 0.20, 16.0, 40.0);
const OPUS_5_5: ModelSpec = spec(1_000_000, 4.0, 0.20, 8.0, 20.0);
const SONNET_5_5: ModelSpec = spec(1_000_000, 2.0, 0.10, 4.0, 10.0);
const HAIKU_5_5: ModelSpec = spec(1_000_000, 0.10, 0.01, 0.20, 0.50);
const ASTRA_6_2: ModelSpec = spec(272_000, 8.0, 0.40, 10.0, 40.0);
const SOL_6_1: ModelSpec = spec(500_000, 2.0, 0.10, 2.50, 10.0);
const TERRA_6_1: ModelSpec = spec(500_000, 1.0, 0.05, 1.25, 5.0);
const LUNA_6: ModelSpec = spec(272_000, 0.10, 0.01, 0.125, 0.50);

/// The first entry with a name the model ID contains wins, so a version precedes any prefix of it.
/// A bare family name prices a version that isn't listed as the family's latest.
const HOSTED_MODELS: &[(&[&str], ModelSpec)] = &[
    (&["fable-5-2", "mythos-5-2"], FABLE_5_2),
    (&["fable-5-1", "mythos-5-1"], spec(1_000_000, 10.0, 0.25, 20.0, 50.0)),
    (&["fable-5", "mythos-5"], spec(1_000_000, 10.0, 1.0, 20.0, 50.0)),
    (&["fable"], FABLE_5_2),
    (&["opus-5-5", "opus-5-6"], OPUS_5_5),
    (
        &["opus-5", "opus-4-6", "opus-4-7", "opus-4-8"],
        spec(1_000_000, 5.0, 0.50, 10.0, 25.0),
    ),
    (&["opus-4-5"], spec(200_000, 5.0, 0.50, 10.0, 25.0)),
    (&["opus-4"], spec(200_000, 15.0, 1.50, 30.0, 75.0)),
    (&["opus"], OPUS_5_5),
    (&["sonnet-5-5", "sonnet-5-6"], SONNET_5_5),
    (&["sonnet-5"], spec(1_000_000, 2.0, 0.20, 4.0, 10.0)),
    (&["sonnet-4-6"], spec(1_000_000, 3.0, 0.30, 6.0, 15.0)),
    (&["sonnet-4"], spec(200_000, 3.0, 0.30, 6.0, 15.0)),
    (&["sonnet"], SONNET_5_5),
    (&["haiku-4-5"], spec(200_000, 1.0, 0.10, 2.0, 5.0)),
    (&["haiku"], HAIKU_5_5),
    (&["gpt-6-astra"], spec(272_000, 10.0, 1.0, 12.50, 50.0)),
    (&["astra"], ASTRA_6_2),
    (&["gpt-6-sol"], spec(272_000, 2.0, 0.20, 2.50, 10.0)),
    (&["gpt-5.6-sol"], spec(272_000, 5.0, 0.50, 6.25, 30.0)),
    (&["sol"], SOL_6_1),
    (&["gpt-5.6-terra"], spec(272_000, 2.0, 0.20, 2.50, 12.0)),
    (&["terra"], TERRA_6_1),
    (&["gpt-5.6-luna"], spec(272_000, 0.20, 0.02, 0.25, 1.20)),
    (&["luna"], LUNA_6),
    (&["gemini-4-carbon"], spec(1_048_576, 4.0, 0.20, 4.0, 20.0)),
    (&["gemini-4-neon"], spec(1_048_576, 3.0, 0.15, 3.0, 15.0)),
    (
        &["gemini-helium", "gemini-4-hydrogen"],
        spec(1_048_576, 1.50, 0.075, 1.50, 7.50),
    ),
    (&["gemini-3.5-flash-lite"], spec(1_048_576, 0.30, 0.03, 0.30, 2.50)),
];

/// Centralized model catalog so inspect, hooks, and eval never duplicate pricing/window literals.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModelCatalog;

impl ModelCatalog {
    pub fn lookup(&self, model: &str) -> Option<ModelSpec> {
        let m = model.to_ascii_lowercase();
        let (_, spec) = HOSTED_MODELS
            .iter()
            .find(|(names, _)| names.iter().any(|name| m.contains(name)))?;
        Some(*spec)
    }
}

/// How full a session may get before its harness compacts it, as the user set it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionLimit {
    pub tokens: u64,
    /// The variable or file it was read from. A flag that overrides it for one session can't be
    /// seen, so wherever the limit is shown, this is too.
    pub set_in: String,
}

/// Pure telemetry data rendered at the hook/CLI edge into the 1-line factual meter.
#[derive(Clone, Debug, PartialEq)]
pub struct MeterSnapshot {
    pub turn: u32,
    pub context_tokens: u64,
    pub context_window: Option<u64>,
    /// Left out if the window is smaller.
    pub compaction_limit: Option<CompactionLimit>,
    pub cumulative: UsageSnapshot,
    pub estimated_cost_usd: Option<f64>,
    pub elapsed_secs: u64,
}

impl MeterSnapshot {
    pub fn render_line(&self) -> String {
        let ctx = format_compact(self.context_tokens);
        let measured_against = match &self.compaction_limit {
            Some(limit) => Some((limit.tokens, format!("limit in {}", limit.set_in))),
            None => self.context_window.map(|window| (window, "window".to_string())),
        };
        let used_percent = |full| self.context_tokens.saturating_mul(100).checked_div(full);
        let ctx_part = match measured_against.and_then(|(full, name)| Some((full, used_percent(full)?, name))) {
            Some((full, pct, name)) => format!("{ctx}/{} ({pct}% of {name})", format_compact(full)),
            None => ctx,
        };
        let total_in = self
            .cumulative
            .input_tokens
            .saturating_add(self.cumulative.cache_write_tokens)
            .saturating_add(self.cumulative.cache_read_tokens);
        let cache_part = match self.cumulative.cache_hit_percent() {
            Some(pct) => format!(" (cache {pct}%)"),
            None => String::new(),
        };
        let cost_part = match self.estimated_cost_usd {
            Some(usd) => format!(" | ~${usd:.2} eq"),
            None => String::new(),
        };
        let mins = self.elapsed_secs as f64 / 60.0;
        format!(
            "[ctx] turn {} (last) | {ctx_part} | in {}{cache_part} out {}{cost_part} | {mins:.1}m",
            self.turn,
            format_compact(total_in),
            format_compact(self.cumulative.output_tokens),
        )
    }
}

fn format_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_normalization_differs_across_claude_codex_agy() {
        let claude = UsageSnapshot::from_claude(1_200, 18_000, 30_000, 240);
        assert_eq!(claude.context_tokens, 49_200);

        let codex = UsageSnapshot::from_codex(42_000, 30_000, 450);
        assert_eq!(codex.context_tokens, 42_000);
        assert_eq!(codex.input_tokens, 12_000);
        assert_eq!(codex.cache_read_tokens, 30_000);

        let agy = UsageSnapshot::from_agy(2_843, 52_832, 335);
        assert_eq!(agy.context_tokens, 55_675);
    }

    #[test]
    fn a_reply_reported_by_several_rows_counts_once() {
        let row = |reply_id: &str, output| ReplyUsage {
            reply_id: reply_id.into(),
            usage: UsageSnapshot::from_claude(100, 0, 900, output),
        };
        let mut session = SessionUsage::default();
        for reply in [row("a", 1), row("a", 1), row("a", 40), row("b", 10)] {
            session.record(reply);
        }
        assert_eq!(session.turns, 2);
        assert_eq!(
            session.cumulative,
            UsageSnapshot {
                context_tokens: 1_000,
                input_tokens: 200,
                cache_read_tokens: 1_800,
                cache_write_tokens: 0,
                output_tokens: 50
            }
        );
        assert_eq!(session.last().unwrap().output_tokens, 10);
    }

    #[test]
    fn a_reported_model_name_takes_its_own_versions_price() {
        for (model, input_per_m, context_window) in [
            ("gemini-helium-medium", 1.50, 1_048_576),
            ("gemini-4-hydrogen-tiered-xhigh", 1.50, 1_048_576),
            ("claude-opus-5-5-high", 4.0, 1_000_000),
            ("claude-opus-5", 5.0, 1_000_000),
            ("claude-sonnet-4-5-20250929", 3.0, 200_000),
            ("claude-fable-5-2", 8.0, 1_000_000),
            ("gpt-6-astra", 10.0, 272_000),
            ("gpt-6.1-sol", 2.0, 500_000),
        ] {
            let spec = ModelCatalog.lookup(model).unwrap();
            assert_eq!(
                (spec.input_per_m, spec.context_window),
                (input_per_m, context_window),
                "{model}"
            );
        }
        assert_eq!(ModelCatalog.lookup("gemini-pro-orchestrator"), None);
    }

    #[test]
    fn a_session_costs_each_kind_of_token_at_its_own_price() {
        let spec = ModelSpec {
            context_window: 200_000,
            input_per_m: 3.0,
            cache_read_per_m: 0.5,
            cache_write_per_m: 6.0,
            output_per_m: 15.0,
        };
        let cost = spec.estimate_cost_usd(UsageSnapshot {
            context_tokens: 200_000,
            input_tokens: 2_000_000,
            cache_read_tokens: 10_000_000,
            cache_write_tokens: 500_000,
            output_tokens: 400_000,
        });
        assert!((cost - (6.0 + 5.0 + 3.0 + 6.0)).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn the_cache_hit_rate_is_the_share_of_all_input_read_from_the_cache() {
        let usage = UsageSnapshot::from_claude(50, 150, 800, 9_000);
        assert_eq!(usage.cache_hit_percent(), Some(80));
        assert_eq!(UsageSnapshot::default().cache_hit_percent(), None);
    }

    #[test]
    fn unknown_model_omits_percent_and_cost() {
        let snap = MeterSnapshot {
            turn: 3,
            context_tokens: 12_500,
            context_window: None,
            compaction_limit: None,
            cumulative: UsageSnapshot::from_claude(12_500, 0, 0, 500),
            estimated_cost_usd: None,
            elapsed_secs: 90,
        };
        let line = snap.render_line();
        assert!(line.starts_with("[ctx] turn 3 (last) | 12.5k |"));
        assert!(!line.contains("12.5k/"));
        assert!(!line.contains('$'));
    }

    #[test]
    fn the_meter_names_what_it_measures_against() {
        let window = MeterSnapshot {
            turn: 1,
            context_tokens: 50_000,
            context_window: Some(1_000_000),
            compaction_limit: None,
            cumulative: UsageSnapshot::default(),
            estimated_cost_usd: None,
            elapsed_secs: 0,
        };
        assert!(window.render_line().contains("| 50.0k/1.0M (5% of window) |"));

        let limit = MeterSnapshot {
            compaction_limit: Some(CompactionLimit {
                tokens: 200_000,
                set_in: "user config.toml".into(),
            }),
            ..window
        };
        let line = limit.render_line();
        assert!(
            line.contains("| 50.0k/200.0k (25% of limit in user config.toml) |"),
            "{line}"
        );
    }
}
