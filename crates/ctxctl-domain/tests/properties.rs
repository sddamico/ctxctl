#[path = "../../../tests/support/planted_secret.rs"]
mod planted_secret;

use ctxctl_domain::{
    ArtifactTrail, CompactionGeneration, EffectStatus, InspectReport, Redactor, ReplyUsage, SessionUsage, ToolEffect,
    UsageSnapshot,
};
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

/// Each reply is the rows that report it, and the last row has its final usage.
#[property_test]
fn a_session_adds_up_the_final_usage_of_each_reply(
    #[strategy = vec(vec(usage(), 1..5), 1..20)] replies: Vec<Vec<UsageSnapshot>>,
) {
    let mut session = SessionUsage::default();
    for (n, rows) in replies.iter().enumerate() {
        for &usage in rows {
            session.record(ReplyUsage {
                reply_id: format!("reply-{n}"),
                usage,
            });
        }
    }

    let finals: Vec<UsageSnapshot> = replies.iter().filter_map(|rows| rows.last().copied()).collect();
    let total = |field: fn(&UsageSnapshot) -> u64| finals.iter().map(field).sum::<u64>();
    prop_assert_eq!(session.turns as usize, replies.len());
    prop_assert_eq!(session.last(), finals.last().copied());
    prop_assert_eq!(session.cumulative.input_tokens, total(|u| u.input_tokens));
    prop_assert_eq!(session.cumulative.cache_read_tokens, total(|u| u.cache_read_tokens));
    prop_assert_eq!(session.cumulative.cache_write_tokens, total(|u| u.cache_write_tokens));
    prop_assert_eq!(session.cumulative.output_tokens, total(|u| u.output_tokens));
}

fn effect() -> impl Strategy<Value = ToolEffect> {
    let status = EffectStatus::Confirmed;
    // Any character, because JSON escapes make some of them longer.
    (0..4, any::<String>()).prop_map(move |(kind, text)| match kind {
        0 => ToolEffect::Create { path: text, status },
        1 => ToolEffect::Edit { path: text, status },
        2 => ToolEffect::Read { path: text, status },
        _ => ToolEffect::Exec { summary: text, status },
    })
}

#[property_test]
fn a_trail_cut_to_a_byte_budget_keeps_the_latest_changes_and_counts_the_rest(
    #[strategy = vec(effect(), 0..60)] effects: Vec<ToolEffect>,
    #[strategy = 0..20_usize] max_reads: usize,
    #[strategy = 400..12_000_usize] max_bytes: usize,
) {
    let all = ArtifactTrail::fold(effects);
    let (trail, omitted) = all.bounded(usize::MAX, max_reads, usize::MAX);
    let whole = InspectReport {
        indexed_through: None,
        total_events: 0,
        compaction_generation: CompactionGeneration(0),
        model: None,
        last_usage: None,
        context_window: None,
        compaction_limit: None,
        estimated_active_tokens: 0,
        estimated_cost_usd: None,
        items: Vec::new(),
        artifact_trail: Some(trail),
        trail_omitted: (!omitted.is_empty()).then_some(omitted),
        workspace_snapshot: None,
    };
    let bytes = |report: &InspectReport| serde_json::to_string(report).unwrap().len();
    let mut cut = whole.clone();
    cut.fit_trail(max_bytes);

    prop_assert!(bytes(&cut) <= max_bytes);
    if bytes(&whole) <= max_bytes {
        prop_assert_eq!(&cut, &whole);
    }

    let (kept, omitted) = (cut.artifact_trail.unwrap(), cut.trail_omitted.unwrap_or_default());
    let count = |kind: fn(&ToolEffect) -> bool| kept.entries.iter().filter(|e| kind(e)).count();
    let latest = all.bounded(
        count(ToolEffect::is_mutation),
        count(|e| matches!(e, ToolEffect::Read { .. })),
        count(|e| matches!(e, ToolEffect::Exec { .. })),
    );
    prop_assert_eq!(&latest, &(kept.clone(), omitted));
    if omitted.mutations > 0 {
        prop_assert!(
            kept.entries.iter().all(ToolEffect::is_mutation),
            "changes outrank reads and commands"
        );
    }
}
