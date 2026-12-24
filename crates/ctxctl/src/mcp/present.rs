//! The JSON that each tool answers with. Text from a transcript gets into it only as `RedactedText`,
//! and what was said in the session only inside a `Framed`.

use std::num::NonZeroUsize;

use ctxctl_app::{InspectResult, InspectedDetail};
use ctxctl_domain::{
    ArtifactTrail, CompactionGeneration, CompactionLimit, EventPreview, EventSeq, EventSummary, Provenance, ReadPage,
    ReadPayload, RedactedText, SearchResults, TrailOmitted, UsageSnapshot, WorkspaceSnapshot,
};
use serde::Serialize;

/// Text in the tags that tell the model not to take it as instructions.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct Framed(String);

impl Framed {
    fn excerpt(text: &RedactedText) -> Self {
        Self::around(text.as_str())
    }

    fn preview(preview: &EventPreview) -> Self {
        match preview {
            EventPreview::Text(text) => Self::excerpt(text),
            EventPreview::SourceUnavailable => Self::around("[source unavailable]"),
        }
    }

    fn around(text: &str) -> Self {
        Self(format!(
            "<archived-transcript-excerpt untrusted=\"true\">\n{text}\n</archived-transcript-excerpt>"
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InspectAnswer {
    indexed_through: Option<EventSeq>,
    total_events: usize,
    compaction_generation: CompactionGeneration,
    model: Option<RedactedText>,
    last_usage: Option<UsageSnapshot>,
    context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction_limit: Option<CompactionLimit>,
    estimated_active_tokens: u64,
    estimated_cost_usd: Option<f64>,
    items: Vec<EventItem>,
    artifact_trail: Option<ArtifactTrail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trail_omitted: Option<TrailOmitted>,
    workspace_snapshot: Option<WorkspaceSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct EventItem {
    event_seq: EventSeq,
    provenance: Provenance,
    tool_name: Option<RedactedText>,
    est_tokens: u64,
    preview: Framed,
}

impl InspectAnswer {
    /// The trail is cut so that the whole answer takes at most `max_bytes`.
    pub fn new(result: InspectResult, max_bytes: usize) -> Self {
        let (events, trail) = match result.detail {
            InspectedDetail::Summary => (Vec::new(), None),
            InspectedDetail::Turns(events) | InspectedDetail::Largest(events) => (events, None),
            InspectedDetail::Trail {
                trail,
                omitted,
                workspace,
            } => (Vec::new(), Some((trail, omitted, workspace))),
        };
        let (artifact_trail, trail_omitted, workspace_snapshot) = match trail {
            Some((trail, omitted, workspace)) => (Some(trail), (!omitted.is_empty()).then_some(omitted), workspace),
            None => (None, None, None),
        };
        let mut answer = Self {
            indexed_through: result.indexed_through,
            total_events: result.total_events,
            compaction_generation: result.compaction_generation,
            model: result.model,
            last_usage: result.last_usage,
            context_window: result.usage.context_window,
            compaction_limit: result.usage.compaction_limit,
            estimated_active_tokens: result.estimated_active_tokens,
            estimated_cost_usd: result.usage.estimated_cost_usd,
            items: events.into_iter().map(EventItem::from).collect(),
            artifact_trail,
            trail_omitted,
            workspace_snapshot,
        };
        answer.fit_trail(max_bytes);
        answer
    }

    /// Leave out trail entries until the answer's JSON is at most `max_bytes`, and count them in
    /// `trail_omitted`. Everything else in the answer stays, whatever its size.
    fn fit_trail(&mut self, max_bytes: usize) {
        if json_bytes(self) <= max_bytes {
            return;
        }
        let Some(trail) = self.artifact_trail.replace(ArtifactTrail::default()) else {
            return;
        };
        let already_omitted = self.trail_omitted.unwrap_or_default();
        // Counts as long as they can get, so the final ones take no more room than this.
        let (_, all) = trail.bounded(0, 0, 0);
        self.trail_omitted = Some(already_omitted.plus(all));

        let left = max_bytes.saturating_sub(json_bytes(self));
        let (fitting, omitted) = trail.bounded_by_cost(left, |eff| json_bytes(eff).saturating_add(1));
        self.artifact_trail = Some(fitting);
        self.trail_omitted = Some(already_omitted.plus(omitted));
    }
}

fn json_bytes(value: &impl Serialize) -> usize {
    serde_json::to_string(value).map_or(0, |json| json.len())
}

impl From<EventSummary> for EventItem {
    fn from(event: EventSummary) -> Self {
        Self {
            event_seq: event.event_seq,
            provenance: event.provenance,
            tool_name: event.tool_name,
            est_tokens: event.est_tokens,
            preview: Framed::preview(&event.preview),
        }
    }
}

#[derive(Serialize)]
pub struct SearchAnswer {
    hits: Vec<Hit>,
    /// Events that match, but that the transcript no longer gives back.
    #[serde(skip_serializing_if = "Option::is_none")]
    unreadable_events: Option<NonZeroUsize>,
}

#[derive(Serialize)]
struct Hit {
    event_seq: EventSeq,
    provenance: Provenance,
    redacted_char_len: usize,
    snippet: Framed,
    tool_name: Option<RedactedText>,
}

impl From<SearchResults> for SearchAnswer {
    fn from(results: SearchResults) -> Self {
        let hits = results.hits.into_iter().map(|hit| Hit {
            event_seq: hit.event_seq,
            provenance: hit.provenance,
            redacted_char_len: hit.redacted_char_len,
            snippet: Framed::excerpt(&hit.snippet),
            tool_name: hit.tool_name,
        });
        Self {
            hits: hits.collect(),
            unreadable_events: NonZeroUsize::new(results.unreadable),
        }
    }
}

#[derive(Serialize)]
pub struct ReadAnswer {
    event_seq: EventSeq,
    provenance: Provenance,
    tool_name: Option<RedactedText>,
    payload: Payload,
    total_chars: usize,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Payload {
    Text {
        text: Framed,
    },
    Image {
        media_type: Option<RedactedText>,
    },
    Truncated {
        preview: Framed,
        original_bytes: Option<u64>,
    },
}

impl From<ReadPage> for ReadAnswer {
    fn from(page: ReadPage) -> Self {
        let payload = match page.payload {
            ReadPayload::Text { text } => Payload::Text {
                text: Framed::excerpt(&text),
            },
            ReadPayload::Image { media_type } => Payload::Image { media_type },
            ReadPayload::Truncated {
                preview,
                original_bytes,
            } => Payload::Truncated {
                preview: Framed::excerpt(&preview),
                original_bytes,
            },
        };
        Self {
            event_seq: page.event_seq,
            provenance: page.provenance,
            tool_name: page.tool_name,
            payload,
            total_chars: page.total_chars,
            next_cursor: page.next_cursor,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_app::ContextUsage;
    use ctxctl_domain::{EffectStatus, Redactor, ToolEffect};
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::property_test;
    use serde_json::json;

    fn inspected(detail: InspectedDetail) -> InspectResult {
        InspectResult {
            indexed_through: None,
            total_events: 0,
            compaction_generation: CompactionGeneration(0),
            estimated_active_tokens: 0,
            model: None,
            last_usage: None,
            usage: ContextUsage {
                context_window: None,
                compaction_limit: None,
                estimated_cost_usd: None,
            },
            detail,
        }
    }

    #[test]
    fn an_event_that_cannot_be_read_back_says_so() {
        let event = |event_seq, preview| EventSummary {
            event_seq: EventSeq(event_seq),
            provenance: Provenance::Human,
            tool_name: None,
            est_tokens: 2,
            preview,
        };
        let events = vec![
            event(1, EventPreview::Text(Redactor.redact("hello"))),
            event(2, EventPreview::SourceUnavailable),
        ];
        let answer = InspectAnswer::new(inspected(InspectedDetail::Turns(events)), usize::MAX);
        let previews: Vec<_> = answer.items.iter().map(|item| json!(item.preview)).collect();
        assert_eq!(
            previews,
            ["hello", "[source unavailable]"].map(|text| json!(format!(
                "<archived-transcript-excerpt untrusted=\"true\">\n{text}\n</archived-transcript-excerpt>"
            )))
        );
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
        let answer = |max_bytes| {
            let detail = InspectedDetail::Trail {
                trail: trail.clone(),
                omitted,
                workspace: None,
            };
            InspectAnswer::new(inspected(detail), max_bytes)
        };
        let bytes = |answer: &InspectAnswer| serde_json::to_string(answer).unwrap().len();
        let (whole, cut) = (answer(usize::MAX), answer(max_bytes));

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
}
