use ctxctl_domain::{METER_PREFIX, MeterSnapshot};

/// The one-line meter. It leaves out what isn't known.
pub fn meter_line(snap: &MeterSnapshot) -> String {
    let used = compact(snap.context_tokens);
    let context = match (snap.capacity_tokens(), snap.used_percent()) {
        (Some(capacity), Some(percent)) => {
            let measured_against = match &snap.compaction_limit {
                Some(limit) => format!("limit in {}", limit.set_in),
                None => "window".to_string(),
            };
            format!("{used}/{} ({percent}% of {measured_against})", compact(capacity))
        }
        (None, _) | (_, None) => used,
    };
    let cache = match snap.cumulative.cache_hit_percent() {
        Some(percent) => format!(" (cache {percent}%)"),
        None => String::new(),
    };
    let cost = match snap.estimated_cost_usd {
        Some(usd) => format!(" | ~${usd:.2} eq"),
        None => String::new(),
    };
    format!(
        "{METER_PREFIX}turn {} (last) | {context} | in {}{cache} out {}{cost} | {:.1}m",
        snap.turn,
        compact(snap.cumulative.total_input_tokens()),
        compact(snap.cumulative.output_tokens),
        snap.elapsed_secs as f64 / 60.0,
    )
}

fn compact(n: u64) -> String {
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
    use ctxctl_domain::{CompactionLimit, UsageSnapshot};

    #[test]
    fn the_model_gets_this_meter_line() {
        let snap = MeterSnapshot {
            turn: 367,
            context_tokens: 202_700,
            context_window: Some(1_000_000),
            compaction_limit: None,
            cumulative: UsageSnapshot {
                context_tokens: 202_700,
                input_tokens: 1_200_000,
                cache_read_tokens: 84_000_000,
                cache_write_tokens: 1_300_000,
                output_tokens: 455_900,
            },
            estimated_cost_usd: Some(42.636),
            elapsed_secs: 5_430,
        };
        assert_eq!(
            meter_line(&snap),
            "[ctx] turn 367 (last) | 202.7k/1.0M (20% of window) | in 86.5M (cache 97%) out 455.9k | ~$42.64 eq | 90.5m"
        );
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
        let line = meter_line(&snap);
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
        assert!(meter_line(&window).contains("| 50.0k/1.0M (5% of window) |"));

        let limit = MeterSnapshot {
            compaction_limit: Some(CompactionLimit {
                tokens: 200_000,
                set_in: "user config.toml".into(),
            }),
            ..window
        };
        let line = meter_line(&limit);
        assert!(
            line.contains("| 50.0k/200.0k (25% of limit in user config.toml) |"),
            "{line}"
        );
    }
}
