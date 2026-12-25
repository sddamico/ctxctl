//! The JSON that each tool answers with. What was said in the session gets into it only inside
//! a `Framed`, and the names of tools and models only as `RedactedName`s.

use std::mem;
use std::num::NonZeroUsize;

use ctxctl_app::{InspectResult, InspectedDetail};
use ctxctl_domain::{
    ArtifactTrail, CompactionGeneration, CompactionLimit, EventPreview, EventSeq, EventSummary, Provenance, ReadCursor,
    ReadPage, ReadPayload, RedactedName, SearchResults, SkippedRows, TrailOmitted, UsageSnapshot, WorkspaceSnapshot,
};
use serde::Serialize;

use super::frame::Framed;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InspectAnswer {
    indexed_through: Option<EventSeq>,
    total_events: usize,
    compaction_generation: CompactionGeneration,
    model: Option<RedactedName>,
    last_usage: Option<UsageSnapshot>,
    context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compaction_limit: Option<CompactionLimit>,
    estimated_active_tokens: u64,
    estimated_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "SkippedRows::is_empty")]
    skipped_rows: SkippedRows,
    items: Vec<EventItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items_omitted: Option<NonZeroUsize>,
    artifact_trail: Option<ArtifactTrail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trail_omitted: Option<TrailOmitted>,
    workspace_snapshot: Option<WorkspaceSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct EventItem {
    event_seq: EventSeq,
    provenance: Provenance,
    tool_name: Option<RedactedName>,
    est_tokens: u64,
    preview: Preview,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum Preview {
    Excerpt(Framed),
    /// Our own words, so not in a frame.
    Notice(&'static str),
}

impl InspectAnswer {
    /// Takes at most `max_bytes`, and counts the events, trail entries and changed files it leaves out for that.
    pub fn new(result: InspectResult, max_bytes: usize) -> Self {
        let mut skipped_rows = SkippedRows::default();
        let (events, trail) = match result.detail {
            InspectedDetail::Summary(skipped) => {
                skipped_rows = skipped;
                (Vec::new(), None)
            }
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
            skipped_rows,
            items: events.into_iter().map(EventItem::from).collect(),
            items_omitted: None,
            artifact_trail,
            trail_omitted,
            workspace_snapshot,
        };
        if json_bytes(&answer) > max_bytes {
            answer.fit_items(max_bytes);
            answer.fit_workspace(max_bytes);
            answer.fit_trail(max_bytes);
        }
        answer
    }

    fn fit_items(&mut self, max_bytes: usize) {
        let items = mem::take(&mut self.items);
        self.items_omitted = NonZeroUsize::new(items.len());
        let room = max_bytes.saturating_sub(json_bytes(self));
        (self.items, self.items_omitted) = first_fitting(items, room);
    }

    /// The checkout's changed files take at most half of the answer, which leaves the rest to the trail.
    /// `changed_count` says how many there are.
    fn fit_workspace(&mut self, max_bytes: usize) {
        if let Some(WorkspaceSnapshot::Dirty {
            changed_paths,
            changed_count,
            ..
        }) = &mut self.workspace_snapshot
        {
            changed_count.get_or_insert(changed_paths.len());
            (*changed_paths, _) = first_fitting(mem::take(changed_paths), max_bytes / 2);
        }
    }

    /// Leaves out trail entries until the answer fits, and counts them in `trail_omitted`.
    fn fit_trail(&mut self, max_bytes: usize) {
        let Some(trail) = &mut self.artifact_trail else {
            return;
        };
        let trail = mem::take(trail);
        let already_omitted = self.trail_omitted.unwrap_or_default();
        // Counts as long as they can get, so the final ones take no more room than this.
        let (_, all) = trail.bounded(0, 0, 0);
        self.trail_omitted = Some(already_omitted.plus(all));

        let left = max_bytes.saturating_sub(json_bytes(self));
        let (fitting, omitted) = trail.bounded_by_cost(left, |eff| json_bytes(eff).saturating_add(1));
        self.artifact_trail = Some(fitting);
        let omitted = already_omitted.plus(omitted);
        self.trail_omitted = (!omitted.is_empty()).then_some(omitted);
    }
}

/// The items from the start of a list that take at most `max_bytes` as JSON, and how many are left out.
fn first_fitting<T: Serialize>(mut items: Vec<T>, max_bytes: usize) -> (Vec<T>, Option<NonZeroUsize>) {
    let mut left = max_bytes;
    let fitting = items
        .iter()
        .take_while(|item| {
            // The comma after it too.
            let rest = left.checked_sub(json_bytes(item).saturating_add(1));
            left = rest.unwrap_or(0);
            rest.is_some()
        })
        .count();
    let omitted = NonZeroUsize::new(items.len().saturating_sub(fitting));
    items.truncate(fitting);
    (items, omitted)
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
            preview: match &event.preview {
                EventPreview::Text(text) => Preview::Excerpt(text.into()),
                EventPreview::SourceUnavailable => Preview::Notice("[source unavailable]"),
            },
        }
    }
}

#[derive(Serialize)]
pub struct SearchAnswer {
    hits: Vec<Hit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hits_omitted: Option<NonZeroUsize>,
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
    tool_name: Option<RedactedName>,
}

impl SearchAnswer {
    /// Takes at most `max_bytes`, and counts the hits it leaves out for that. The best come first.
    pub fn new(results: SearchResults, max_bytes: usize) -> Self {
        let hits = results.hits.into_iter().map(|hit| Hit {
            event_seq: hit.event_seq,
            provenance: hit.provenance,
            redacted_char_len: hit.redacted_char_len,
            snippet: Framed::from(&hit.snippet),
            tool_name: hit.tool_name,
        });
        let mut answer = Self {
            hits: hits.collect(),
            hits_omitted: None,
            unreadable_events: NonZeroUsize::new(results.unreadable),
        };
        if json_bytes(&answer) > max_bytes {
            let hits = mem::take(&mut answer.hits);
            answer.hits_omitted = NonZeroUsize::new(hits.len());
            let room = max_bytes.saturating_sub(json_bytes(&answer));
            (answer.hits, answer.hits_omitted) = first_fitting(hits, room);
        }
        answer
    }
}

#[derive(Serialize)]
pub struct ReadAnswer {
    event_seq: EventSeq,
    provenance: Provenance,
    tool_name: Option<RedactedName>,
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
        media_type: Option<RedactedName>,
    },
    Truncated {
        preview: Framed,
        original_bytes: Option<u64>,
    },
}

impl ReadAnswer {
    /// Takes at most `max_bytes`: a page that is too long stops earlier, and its cursor goes on from there.
    pub fn new(page: ReadPage, max_bytes: usize) -> Self {
        let fits = |page: &ReadPage| json_bytes(&Self::from(page.clone())) <= max_bytes;
        page.cut_to_fit(fits).into()
    }
}

impl From<ReadPage> for ReadAnswer {
    fn from(page: ReadPage) -> Self {
        let payload = match page.payload {
            ReadPayload::Text { text } => Payload::Text {
                text: Framed::from(&text),
            },
            ReadPayload::Image { media_type } => Payload::Image { media_type },
            ReadPayload::Truncated {
                preview,
                original_bytes,
            } => Payload::Truncated {
                preview: Framed::from(&preview),
                original_bytes,
            },
        };
        Self {
            event_seq: page.event_seq,
            provenance: page.provenance,
            tool_name: page.tool_name,
            payload,
            total_chars: page.total_chars,
            next_cursor: page.next_cursor.map(ReadCursor::encode),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ctxctl_app::ContextUsage;
    use ctxctl_domain::{EffectStatus, Redactor, SearchHit, ToolEffect};
    use proptest::collection::vec;
    use proptest::prelude::*;
    use proptest::property_test;
    use serde_json::{Value, json};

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
        let framed = Framed::from(&Redactor.redact("hello"));
        assert_eq!(previews, [json!(framed), json!("[source unavailable]")]);
    }

    #[property_test]
    fn a_list_cut_to_a_byte_budget_keeps_its_start_and_counts_the_rest(
        #[strategy = vec(any::<String>(), 0..40)] texts: Vec<String>,
        #[strategy = 600..12_000_usize] max_bytes: usize,
    ) {
        let texts = || (1..).zip(texts.iter().map(|text| Redactor.redact(text)));
        let inspect = |max_bytes| {
            let events = texts().map(|(seq, text)| EventSummary {
                event_seq: EventSeq(seq),
                provenance: Provenance::Human,
                tool_name: None,
                est_tokens: 2,
                preview: EventPreview::Text(text),
            });
            let answer = InspectAnswer::new(inspected(InspectedDetail::Turns(events.collect())), max_bytes);
            (json!(answer), "items", "items_omitted")
        };
        let search = |max_bytes| {
            let hits = texts().map(|(seq, snippet)| SearchHit {
                event_seq: EventSeq(seq),
                provenance: Provenance::Human,
                tool_name: None,
                snippet,
                redacted_char_len: 9,
            });
            let results = SearchResults {
                hits: hits.collect(),
                unreadable: 1,
            };
            (json!(SearchAnswer::new(results, max_bytes)), "hits", "hits_omitted")
        };
        for ((cut, listed, omitted), (whole, ..)) in [
            (inspect(max_bytes), inspect(usize::MAX)),
            (search(max_bytes), search(usize::MAX)),
        ] {
            let bytes = |answer: &Value| answer.to_string().len();
            prop_assert!(bytes(&cut) <= max_bytes, "{}", cut);
            if bytes(&whole) <= max_bytes {
                prop_assert_eq!(&cut, &whole);
                continue;
            }
            let (kept, all) = (cut[listed].as_array().unwrap(), whole[listed].as_array().unwrap());
            prop_assert!(all.starts_with(kept));
            let left_out = &all[kept.len()..];
            prop_assert_eq!(&cut[omitted], &json!(left_out.len()));
            // A comma goes before the next one, and room is kept for one after it and for a count of them all.
            let digits = |count: usize| count.to_string().len();
            let spare_digits = digits(all.len()).saturating_sub(digits(left_out.len()));
            let with_next = [bytes(&cut), bytes(&left_out[0]), 2, spare_digits]
                .iter()
                .sum::<usize>();
            prop_assert!(with_next > max_bytes, "there was room for another");
        }
    }

    #[test]
    fn a_checkout_with_long_paths_leaves_room_for_the_trail() {
        let changed_paths: Vec<String> = (0..50).map(|n| format!("{}{n}.rs", "module/".repeat(40))).collect();
        let edits = (0..50).map(|n| ToolEffect::Edit {
            path: format!("/repo/src/file_{n}.rs"),
            status: EffectStatus::Confirmed,
        });
        let detail = InspectedDetail::Trail {
            trail: ArtifactTrail::fold(edits),
            omitted: TrailOmitted::default(),
            workspace: Some(WorkspaceSnapshot::Dirty {
                branch: Some("main".into()),
                head: "abc1234".into(),
                changed_paths,
                changed_count: Some(75),
            }),
        };
        let answer = json!(InspectAnswer::new(inspected(detail), 10_240));
        assert!(answer.to_string().len() <= 10_240);
        assert_eq!(answer["workspace_snapshot"]["changed_count"], 75);
        assert!(
            !answer["workspace_snapshot"]["changed_paths"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(answer["artifact_trail"]["entries"].as_array().unwrap().len(), 50);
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
