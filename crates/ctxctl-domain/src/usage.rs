use serde::{Deserialize, Serialize};

use crate::RedactedName;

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

    /// Everything sent to the model, cached or not.
    pub fn total_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.cache_read_tokens)
    }

    pub fn cache_hit_percent(&self) -> Option<u64> {
        self.cache_read_tokens
            .saturating_mul(100)
            .checked_div(self.total_input_tokens())
    }

    /// Adds the tokens of `turn`, and takes its context.
    pub fn add_cumulative(&mut self, turn: UsageSnapshot) {
        *self = Self {
            context_tokens: turn.context_tokens,
            input_tokens: self.input_tokens.saturating_add(turn.input_tokens),
            cache_read_tokens: self.cache_read_tokens.saturating_add(turn.cache_read_tokens),
            cache_write_tokens: self.cache_write_tokens.saturating_add(turn.cache_write_tokens),
            output_tokens: self.output_tokens.saturating_add(turn.output_tokens),
        };
    }
}

/// Usage that a transcript row reports for one model reply. Several rows can report the same reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyUsage {
    pub reply_id: String,
    pub usage: UsageSnapshot,
}

/// A model without a name is one that the transcript doesn't name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: Option<RedactedName>,
    pub usage: UsageSnapshot,
}

/// One model reply, with the usage that its latest row reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub model: Option<RedactedName>,
    pub reply: ReplyUsage,
}

/// A session's usage so far. One model reply is one turn, however many rows report it, and the last of
/// them has its final usage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionUsage {
    pub turns: u32,
    /// What the turns before the last add up to, for each model.
    pub earlier: Vec<ModelUsage>,
    pub last: Option<Turn>,
}

impl SessionUsage {
    pub fn last(&self) -> Option<UsageSnapshot> {
        self.last.as_ref().map(|turn| turn.reply.usage)
    }

    /// The last reply again, for a context that changed since.
    pub fn last_with_context(&self, context_tokens: u64) -> Option<ReplyUsage> {
        let mut reply = self.last.as_ref()?.reply.clone();
        reply.usage.context_tokens = context_tokens;
        Some(reply)
    }

    /// What all replies add up to, with the context of the last.
    pub fn cumulative(&self) -> UsageSnapshot {
        let mut sum = UsageSnapshot::default();
        for total in &self.earlier {
            sum.add_cumulative(total.usage);
        }
        sum.add_cumulative(self.last().unwrap_or_default());
        sum
    }

    pub fn record(&mut self, turn: Turn) {
        match self.last.take() {
            Some(last) if last.reply.reply_id == turn.reply.reply_id => {}
            Some(last) => {
                self.turns = self.turns.saturating_add(1);
                add_turn(&mut self.earlier, last);
            }
            None => self.turns = 1,
        }
        self.last = Some(turn);
    }
}

fn add_turn(totals: &mut Vec<ModelUsage>, turn: Turn) {
    match totals.iter_mut().find(|total| total.model == turn.model) {
        Some(total) => total.usage.add_cumulative(turn.reply.usage),
        None => totals.push(ModelUsage {
            model: turn.model,
            usage: turn.reply.usage,
        }),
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

/// The first entry that names the model wins. `*` stands for any version, which prices one that isn't
/// listed as the family's latest. A name of one word is an alias that a harness takes in place of an ID.
const HOSTED_MODELS: &[(&[&str], ModelSpec)] = &[
    (&["claude-fable-5-2", "claude-mythos-5-2"], FABLE_5_2),
    (
        &["claude-fable-5-1", "claude-mythos-5-1"],
        spec(1_000_000, 10.0, 0.25, 20.0, 50.0),
    ),
    (
        &["claude-fable-5", "claude-mythos-5"],
        spec(1_000_000, 10.0, 1.0, 20.0, 50.0),
    ),
    (&["claude-fable-*", "fable"], FABLE_5_2),
    (
        &["claude-opus-5", "claude-opus-4-6", "claude-opus-4-7", "claude-opus-4-8"],
        spec(1_000_000, 5.0, 0.50, 10.0, 25.0),
    ),
    (&["claude-opus-4-5"], spec(200_000, 5.0, 0.50, 10.0, 25.0)),
    (
        &["claude-opus-4", "claude-opus-4-0", "claude-opus-4-1"],
        spec(200_000, 15.0, 1.50, 30.0, 75.0),
    ),
    (&["claude-opus-*", "opus"], OPUS_5_5),
    (&["claude-sonnet-5"], spec(1_000_000, 2.0, 0.20, 4.0, 10.0)),
    (&["claude-sonnet-4-6"], spec(1_000_000, 3.0, 0.30, 6.0, 15.0)),
    (
        &["claude-sonnet-4", "claude-sonnet-4-0", "claude-sonnet-4-5"],
        spec(200_000, 3.0, 0.30, 6.0, 15.0),
    ),
    (&["claude-sonnet-*", "sonnet"], SONNET_5_5),
    (&["claude-haiku-4-5"], spec(200_000, 1.0, 0.10, 2.0, 5.0)),
    (&["claude-haiku-*", "haiku"], HAIKU_5_5),
    (&["gpt-6-astra"], spec(272_000, 10.0, 1.0, 12.50, 50.0)),
    (&["gpt-*-astra"], ASTRA_6_2),
    (&["gpt-6-sol"], spec(272_000, 2.0, 0.20, 2.50, 10.0)),
    (&["gpt-5.6-sol"], spec(272_000, 5.0, 0.50, 6.25, 30.0)),
    (&["gpt-*-sol"], SOL_6_1),
    (&["gpt-5.6-terra"], spec(272_000, 2.0, 0.20, 2.50, 12.0)),
    (&["gpt-*-terra"], TERRA_6_1),
    (&["gpt-5.6-luna"], spec(272_000, 0.20, 0.02, 0.25, 1.20)),
    (&["gpt-*-luna"], LUNA_6),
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
    /// `None` for a model that isn't hosted, such as a local one, even if its name contains a hosted one's.
    pub fn lookup(&self, model: &str) -> Option<ModelSpec> {
        let id = model.to_ascii_lowercase();
        // A gateway puts the provider first: `anthropic/<id>`, `us.anthropic.<id>`.
        let id = id.rsplit('/').next().unwrap_or_default();
        let id = id.rsplit_once("anthropic.").map_or(id, |(_, id)| id);
        // Claude Code adds `[1m]`.
        let id = id.split('[').next().unwrap_or_default();
        let (_, spec) = HOSTED_MODELS
            .iter()
            .find(|(names, _)| names.iter().any(|name| is_named(id, name)))?;
        Some(*spec)
    }

    /// Whether the catalog can't tell two names apart: they have one window and price, or neither is hosted.
    pub fn is_same_model(&self, a: &str, b: &str) -> bool {
        self.lookup(a) == self.lookup(b)
    }

    /// Prices each reply at its own model's rate. `None` before the first reply, and when one came from a
    /// model without a price, because the rest would pass for the whole.
    pub fn estimate_cost_usd(&self, usage: &SessionUsage) -> Option<f64> {
        let mut totals = usage.earlier.clone();
        add_turn(&mut totals, usage.last.clone()?);
        let costs = totals.iter().map(|total| {
            let spec = self.lookup(total.model.as_ref()?.as_str())?;
            Some(spec.estimate_cost_usd(total.usage))
        });
        costs.sum()
    }
}

/// Whether the ID is this name, or this name and more that isn't part of its version, such as a date or
/// an effort level.
fn is_named(id: &str, name: &str) -> bool {
    if !name.contains('-') {
        return id == name;
    }
    let mut id = id.split(['-', '.', '@']).peekable();
    let has_name = name.split(['-', '.']).all(|part| match part {
        "*" => {
            let has_version = id.peek().is_some_and(|part| is_version(part));
            while id.next_if(|part| is_version(part)).is_some() {}
            has_version
        }
        _ => id.next() == Some(part),
    });
    has_name && !id.peek().is_some_and(|part| is_version(part))
}

/// A date has more digits.
fn is_version(part: &str) -> bool {
    matches!(part.len(), 1 | 2) && part.bytes().all(|b| b.is_ascii_digit())
}

/// The window of the model in use, as the harness gives it to a hook.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedWindow {
    pub model: String,
    pub tokens: u64,
}

/// How full a session may get before its harness compacts it, as the user set it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionLimit {
    pub tokens: u64,
    /// The variable or file it was read from. A flag that overrides it for one session can't be
    /// seen, so wherever the limit is shown, this is too.
    pub set_in: String,
}

/// Starts every meter line. The parsers know the meter by it when a transcript records one.
pub const METER_PREFIX: &str = "[ctx] ";

/// What the meter states about a session, once per turn.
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
    /// The most tokens the session may hold: its compaction limit, or the window if that comes first.
    pub fn capacity_tokens(&self) -> Option<u64> {
        let limit = self.compaction_limit.as_ref().map(|limit| limit.tokens);
        limit.or(self.context_window)
    }

    pub fn used_percent(&self) -> Option<u64> {
        self.context_tokens
            .saturating_mul(100)
            .checked_div(self.capacity_tokens()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Redactor;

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
            session.record(Turn { model: None, reply });
        }
        assert_eq!(session.turns, 2);
        assert_eq!(
            session.cumulative(),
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
            ("claude-opus-4-1-20250805", 15.0, 200_000),
            ("claude-opus-5-6[1m]", 4.0, 1_000_000),
            ("us.anthropic.claude-opus-4-5-20251101-v1:0", 5.0, 200_000),
            ("anthropic/claude-sonnet-4.6", 3.0, 1_000_000),
            ("claude-haiku-4-5@20251001", 1.0, 200_000),
            ("opus", 4.0, 1_000_000),
            // Not listed, so they take the price of the family's latest.
            ("claude-opus-5-7", 4.0, 1_000_000),
            ("gpt-7.2-sol", 2.0, 500_000),
        ] {
            let spec = ModelCatalog.lookup(model).unwrap();
            assert_eq!(
                (spec.input_per_m, spec.context_window),
                (input_per_m, context_window),
                "{model}"
            );
        }
    }

    #[test]
    fn a_model_that_only_resembles_a_hosted_one_is_unknown() {
        for model in [
            "gemini-pro-orchestrator",
            "solar-10.7b",
            "consolidated-8b",
            "terrapin-7b",
            "qwen-opus-distill",
            "opus-distill-7b",
            "claude-opus-distill-7b",
            "claude-3-5-sonnet-20241022",
            "local",
            "",
        ] {
            assert_eq!(ModelCatalog.lookup(model), None, "{model}");
        }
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
    fn each_reply_costs_what_its_own_model_charges() {
        let cost = |replies: &[(Option<&str>, &str, u64)]| {
            let mut session = SessionUsage::default();
            for &(model, reply_id, input) in replies {
                let reply = ReplyUsage {
                    reply_id: reply_id.into(),
                    usage: UsageSnapshot::from_claude(input, 0, 0, 0),
                };
                session.record(Turn {
                    model: model.map(|model| Redactor.redact_name(model)),
                    reply,
                });
            }
            ModelCatalog.estimate_cost_usd(&session)
        };
        let (opus, haiku) = (Some("claude-opus-5-5"), Some("claude-haiku-5-5"));
        assert_eq!(cost(&[(opus, "a", 1_000_000), (haiku, "b", 0)]), Some(4.0));
        assert_eq!(cost(&[(opus, "a", 500_000), (opus, "a", 1_000_000)]), Some(4.0));
        assert_eq!(cost(&[(haiku, "a", 1_000_000), (opus, "b", 1_000_000)]), Some(4.1));
        for unpriced in [Some("local"), None] {
            assert_eq!(cost(&[(unpriced, "a", 9), (opus, "b", 9)]), None, "{unpriced:?}");
        }
        assert_eq!(cost(&[]), None);
    }

    #[test]
    fn the_cache_hit_rate_is_the_share_of_all_input_read_from_the_cache() {
        let usage = UsageSnapshot::from_claude(50, 150, 800, 9_000);
        assert_eq!(usage.cache_hit_percent(), Some(80));
        assert_eq!(UsageSnapshot::default().cache_hit_percent(), None);
    }
}
