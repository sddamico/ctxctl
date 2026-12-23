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

/// Centralized model catalog so inspect, hooks, and eval never duplicate pricing/window literals.
#[derive(Clone, Copy, Debug, Default)]
pub struct ModelCatalog;

impl ModelCatalog {
    pub fn lookup(&self, model: &str) -> Option<ModelSpec> {
        let m = model.to_ascii_lowercase();
        if m.contains("fable") || m.contains("opus") {
            Some(ModelSpec {
                context_window: 1_000_000,
                input_per_m: 15.0,
                cache_read_per_m: 1.5,
                cache_write_per_m: 30.0,
                output_per_m: 75.0,
            })
        } else if m.contains("sonnet") {
            Some(ModelSpec {
                context_window: 1_000_000,
                input_per_m: 3.0,
                cache_read_per_m: 0.30,
                cache_write_per_m: 6.0,
                output_per_m: 15.0,
            })
        } else if m.contains("haiku") {
            Some(ModelSpec {
                context_window: 200_000,
                input_per_m: 0.80,
                cache_read_per_m: 0.08,
                cache_write_per_m: 1.60,
                output_per_m: 4.0,
            })
        } else if m.contains("astra") {
            Some(ModelSpec {
                context_window: 272_000,
                input_per_m: 5.0,
                cache_read_per_m: 0.50,
                cache_write_per_m: 5.0,
                output_per_m: 20.0,
            })
        } else if m.contains("sol") {
            Some(ModelSpec {
                context_window: 272_000,
                input_per_m: 2.0,
                cache_read_per_m: 0.20,
                cache_write_per_m: 2.0,
                output_per_m: 8.0,
            })
        } else if m.contains("terra") {
            Some(ModelSpec {
                context_window: 272_000,
                input_per_m: 0.50,
                cache_read_per_m: 0.05,
                cache_write_per_m: 0.50,
                output_per_m: 2.0,
            })
        } else if m.contains("gemini-4-carbon") || m.contains("gemini-4-neon") {
            Some(ModelSpec {
                context_window: 1_000_000,
                input_per_m: 2.50,
                cache_read_per_m: 0.25,
                cache_write_per_m: 2.50,
                output_per_m: 15.0,
            })
        } else if m.contains("gemini-4-hydrogen") {
            Some(ModelSpec {
                context_window: 1_000_000,
                input_per_m: 0.50,
                cache_read_per_m: 0.05,
                cache_write_per_m: 0.50,
                output_per_m: 3.0,
            })
        } else {
            None
        }
    }
}

/// Pure telemetry data rendered at the hook/CLI edge into the 1-line factual meter.
#[derive(Clone, Debug, PartialEq)]
pub struct MeterSnapshot {
    pub turn: u32,
    pub context_tokens: u64,
    pub context_window: Option<u64>,
    pub cumulative: UsageSnapshot,
    pub estimated_cost_usd: Option<f64>,
    pub elapsed_secs: u64,
}

impl MeterSnapshot {
    pub fn render_line(&self) -> String {
        let ctx = format_compact(self.context_tokens);
        let used_percent = |win| self.context_tokens.saturating_mul(100).checked_div(win);
        let ctx_part = match self.context_window.and_then(|win| Some((win, used_percent(win)?))) {
            Some((win, pct)) => format!("{ctx}/{} ({pct}%)", format_compact(win)),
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
    fn unknown_model_omits_percent_and_cost() {
        let snap = MeterSnapshot {
            turn: 3,
            context_tokens: 12_500,
            context_window: None,
            cumulative: UsageSnapshot::from_claude(12_500, 0, 0, 500),
            estimated_cost_usd: None,
            elapsed_secs: 90,
        };
        let line = snap.render_line();
        assert!(line.starts_with("[ctx] turn 3 (last) | 12.5k |"));
        assert!(!line.contains("12.5k/"));
        assert!(!line.contains('$'));
    }
}
