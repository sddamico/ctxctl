#[path = "../../../tests/support/planted_secret.rs"]
mod planted_secret;

use ctxctl_domain::{ModelCatalog, Redactor, ReplyUsage, SessionUsage, Turn, UsageSnapshot};
use planted_secret::{PlantedSecret, planted_secret};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::property_test;

#[property_test(config = ProptestConfig { cases: 4096, ..ProptestConfig::default() })]
fn a_secret_is_hidden_however_it_is_written(#[strategy = planted_secret()] planted: PlantedSecret) {
    let redacted = Redactor.redact(&planted.text);
    prop_assert_eq!(
        planted.leaked_piece(redacted.as_str()),
        None,
        "in {}",
        redacted.as_str()
    );
}

fn usage() -> impl Strategy<Value = UsageSnapshot> {
    let tokens = || 0..2_000_000_u64;
    (tokens(), tokens(), tokens(), tokens(), tokens()).prop_map(
        |(context_tokens, input_tokens, cache_read_tokens, cache_write_tokens, output_tokens)| UsageSnapshot {
            context_tokens,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
        },
    )
}

const MODELS: [Option<&str>; 3] = [Some("claude-opus-5-5"), Some("claude-haiku-5-5"), None];

/// Each reply is the rows that report it, and the last row has its final usage.
#[property_test]
fn a_session_adds_up_the_final_usage_of_each_reply(
    #[strategy = vec((0..MODELS.len(), vec(usage(), 1..5)), 1..20)] replies: Vec<(usize, Vec<UsageSnapshot>)>,
) {
    let mut session = SessionUsage::default();
    for (n, (model, rows)) in replies.iter().enumerate() {
        for &usage in rows {
            let reply = ReplyUsage {
                reply_id: format!("reply-{n}"),
                usage,
            };
            session.record(Turn {
                model: MODELS[*model].map(|model| Redactor.redact_name(model)),
                reply,
            });
        }
    }

    let finals: Vec<UsageSnapshot> = replies.iter().filter_map(|(_, rows)| rows.last().copied()).collect();
    let total = |field: fn(&UsageSnapshot) -> u64| finals.iter().map(field).sum::<u64>();
    prop_assert_eq!(session.turns as usize, replies.len());
    prop_assert_eq!(session.last(), finals.last().copied());
    let cumulative = session.cumulative();
    prop_assert_eq!(cumulative.input_tokens, total(|u| u.input_tokens));
    prop_assert_eq!(cumulative.cache_read_tokens, total(|u| u.cache_read_tokens));
    prop_assert_eq!(cumulative.cache_write_tokens, total(|u| u.cache_write_tokens));
    prop_assert_eq!(cumulative.output_tokens, total(|u| u.output_tokens));

    let priced = replies.iter().map(|(model, rows)| {
        let spec = ModelCatalog.lookup(MODELS[*model]?)?;
        rows.last().map(|&usage| spec.estimate_cost_usd(usage))
    });
    let (expected, cost) = (priced.sum::<Option<f64>>(), ModelCatalog.estimate_cost_usd(&session));
    prop_assert_eq!(cost.is_some(), expected.is_some());
    prop_assert!((cost.unwrap_or_default() - expected.unwrap_or_default()).abs() < 1e-6);
}
