//! What an archive holds: searches, reads, lists and counts of its events, the trail and the usage it recorded.

use std::collections::HashSet;

use ctxctl_domain::{
    ArchivedEvent, ArtifactTrail, CompactionGeneration, EventPreview, EventSeq, EventSummary, HumanQuote, PolicyLimits,
    Provenance, REDACTOR_VERSION, ReadCursor, ReadError, ReadPage, ReadPayload, RedactedName, RedactedText, Redactor,
    ReplyUsage, SearchError, SearchHit, SearchMode, SearchQuery, SearchResults, SessionUsage, SkippedRows, ToolEffect,
    Turn, UnrecognizedRows,
};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::StoreError;
use crate::ingest::SkipReason;
use crate::session_archive::SessionArchive;
use crate::source::{EventKind, read_redacted_event, redact_name};

/// What the transcript says about its model and tokens.
#[derive(Clone, Debug)]
pub struct RecordedUsage {
    pub started_at: u64,
    pub model: Option<RedactedName>,
    pub context_window: Option<u64>,
    pub usage: SessionUsage,
}

/// Each row about a reply has what the replies before it add up to, so the latest row says it all.
pub(crate) fn load_usage(conn: &Connection) -> Result<SessionUsage, StoreError> {
    let mut latest =
        conn.prepare("SELECT turn, earlier_json, model, reply_id, usage_json FROM replies ORDER BY id DESC LIMIT 1")?;
    let mut rows = latest.query([])?;
    let Some(row) = rows.next()? else {
        return Ok(SessionUsage::default());
    };
    Ok(SessionUsage {
        turns: row.get(0)?,
        earlier: serde_json::from_str(&row.get::<_, String>(1)?)?,
        last: Some(Turn {
            model: redact_name(row.get(2)?),
            reply: ReplyUsage {
                reply_id: row.get(3)?,
                usage: serde_json::from_str(&row.get::<_, String>(4)?)?,
            },
        }),
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventCounts {
    pub indexed_through: Option<EventSeq>,
    pub total: usize,
    pub compactions: CompactionGeneration,
    /// In the events since the latest compaction.
    pub estimated_active_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventOrder {
    Heaviest,
    Oldest,
}

impl SessionArchive {
    /// The best matches first.
    pub fn search(&self, query: &SearchQuery, limits: PolicyLimits) -> Result<SearchResults, StoreError> {
        let min_chars = limits.literal_min_chars;
        if query.mode == SearchMode::Literal && query.query.chars().count() < min_chars {
            return Err(SearchError::LiteralQueryTooShort { min_chars }.into());
        }
        let mut results = SearchResults::default();
        let (index, order, matching) = match query.mode {
            SearchMode::Fts => ("events_fts", "bm25(events_fts)", sanitize_fts_query(&query.query)),
            SearchMode::Literal => ("events_trigram", "events_trigram.rowid DESC", trigrams_of(&query.query)),
        };
        let Some(matching) = matching else {
            return Ok(results);
        };
        // `CROSS JOIN` makes SQLite search the index first. The index has no view that ends at the
        // cutoff, but `events` is one. There is no `LIMIT`, because any number of matches can be left out below.
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq, source_offset, source_len, provenance, tool_name, redacted_char_len
             FROM {index} CROSS JOIN events ON seq = {index}.rowid
             WHERE {index} MATCH ?1 ORDER BY {order}"
        ))?;
        let candidates = stmt.query_map([matching], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                provenance(r, 3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, usize>(5)?,
            ))
        })?;

        let needle_lower = query.query.to_ascii_lowercase();
        for candidate in candidates {
            if results.hits.len() >= query.limit {
                break;
            }
            let (seq, off, len, provenance, tool_name, char_len) = candidate?;
            if let Some(allowed) = &query.provenance
                && !allowed.contains(&provenance)
            {
                continue;
            }

            let Ok((redacted, _)) = read_redacted_event(&self.record, EventSeq(seq), off, len) else {
                results.unreadable = results.unreadable.saturating_add(1);
                continue;
            };
            if query.mode == SearchMode::Literal && !redacted.as_str().to_ascii_lowercase().contains(&needle_lower) {
                continue;
            }
            let snippet = extract_snippet(&redacted, &query.query, limits.snippet_radius_chars);
            results.hits.push(SearchHit {
                event_seq: EventSeq(seq),
                provenance,
                tool_name: redact_name(tool_name),
                snippet,
                redacted_char_len: char_len,
            });
        }
        Ok(results)
    }

    pub fn read_event(&self, seq: EventSeq, cursor: Option<&str>, max_chars: usize) -> Result<ReadPage, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT source_offset, source_len, provenance, tool_name FROM events WHERE seq = ?1",
                params![seq.0],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, u64>(1)?,
                        provenance(r, 2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?
            .ok_or(ReadError::EventNotFound(seq))?;

        let char_offset = match cursor {
            Some(c) => ReadCursor::decode(c, REDACTOR_VERSION)?.char_offset,
            None => 0,
        };
        let (off, len, provenance, tool_name) = row;
        let (redacted, kind) = read_redacted_event(&self.record, seq, off, len)?;
        if char_offset > 0 && char_offset >= redacted.char_len() {
            return Err(ReadError::InvalidCursor.into());
        }
        let (text, next) = redacted.slice_chars(char_offset, max_chars.max(1));
        let (payload, next) = match kind {
            EventKind::Text => (ReadPayload::Text { text }, next),
            EventKind::Truncated { original_bytes } => (
                ReadPayload::Truncated {
                    preview: text,
                    original_bytes,
                },
                next,
            ),
            EventKind::Image { media_type } => (ReadPayload::Image { media_type }, None),
        };

        Ok(ReadPage {
            event_seq: seq,
            provenance,
            tool_name: redact_name(tool_name),
            payload,
            char_offset,
            total_chars: redacted.char_len(),
            next_cursor: next.map(ReadCursor::at),
        })
    }

    pub fn artifact_trail(&self) -> Result<ArtifactTrail, StoreError> {
        let mut confirmed = self
            .conn
            .prepare("SELECT event_seq, effect_idx FROM tool_calls WHERE confirmed_seq IS NOT NULL")?;
        let confirmed = confirmed.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let confirmed: HashSet<(u64, usize)> = confirmed.collect::<Result<_, _>>()?;

        let mut events = self
            .conn
            .prepare("SELECT seq, effect_json FROM events ORDER BY seq ASC")?;
        let events = events.query_map([], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?)))?;
        let mut effects = Vec::new();
        for event in events {
            let (seq, list) = event?;
            let list: Vec<ToolEffect> = serde_json::from_str(&list)?;
            effects.extend(list.into_iter().enumerate().map(|(idx, effect)| {
                if confirmed.contains(&(seq, idx)) {
                    effect.confirmed()
                } else {
                    effect
                }
            }));
        }
        Ok(ArtifactTrail::fold(effects))
    }

    pub fn event_counts(&self) -> Result<EventCounts, StoreError> {
        let counts = self.conn.query_row(
            "SELECT MAX(seq), COUNT(*), COUNT(*) FILTER (WHERE is_compaction_boundary = 1),
                    COALESCE(SUM(est_tokens) FILTER (WHERE seq >= (
                        SELECT COALESCE(MAX(seq), 0) FROM events WHERE is_compaction_boundary = 1
                    )), 0)
             FROM events",
            [],
            |r| {
                Ok(EventCounts {
                    indexed_through: r.get::<_, Option<u64>>(0)?.map(EventSeq),
                    total: r.get(1)?,
                    compactions: CompactionGeneration(r.get(2)?),
                    estimated_active_tokens: r.get(3)?,
                })
            },
        )?;
        Ok(counts)
    }

    pub fn list_events(
        &self,
        order: EventOrder,
        limit: usize,
        preview_chars: usize,
    ) -> Result<Vec<EventSummary>, StoreError> {
        let order = match order {
            EventOrder::Heaviest => "est_tokens DESC, seq DESC",
            EventOrder::Oldest => "seq ASC",
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT seq, source_offset, source_len, provenance, tool_name, est_tokens
             FROM events ORDER BY {order} LIMIT ?1"
        ))?;
        let rows = stmt.query_map(params![sql_limit(limit)], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                provenance(r, 3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, u64>(5)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, off, len, provenance, tool_name, est_tokens) = row?;
            let preview = match read_redacted_event(&self.record, EventSeq(seq), off, len) {
                Ok((text, _)) => EventPreview::Text(text.slice_chars(0, preview_chars).0.on_one_line()),
                Err(_) => EventPreview::SourceUnavailable,
            };
            Ok(EventSummary {
                event_seq: EventSeq(seq),
                provenance,
                tool_name: redact_name(tool_name),
                est_tokens,
                preview,
            })
        })
        .collect()
    }

    /// Fails if any of them can't be read back, because the eval would then measure an incomplete history.
    pub fn load_human_quotes(&self) -> Result<Vec<HumanQuote>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, source_offset, source_len FROM events
             WHERE provenance = 'human' ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, off, len) = row?;
            let seq = EventSeq(seq);
            let (text, _) = read_redacted_event(&self.record, seq, off, len)?;
            out.push(HumanQuote { seq, text });
        }
        Ok(out)
    }

    /// Fails if any of them can't be read back, because the eval would then measure an incomplete history.
    pub fn load_redacted_events(&self) -> Result<Vec<ArchivedEvent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, source_offset, source_len, provenance, is_compaction_boundary
             FROM events ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                provenance(r, 3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, off, len, provenance, is_compact) = row?;
            let seq = EventSeq(seq);
            let (text, _) = read_redacted_event(&self.record, seq, off, len)?;
            out.push(ArchivedEvent {
                seq,
                provenance,
                text,
                is_compaction_boundary: is_compact,
            });
        }
        Ok(out)
    }

    pub fn recorded_usage(&self) -> Result<RecordedUsage, StoreError> {
        let latest = self.conn.query_row(
            "SELECT model, context_window FROM model_changes ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        let (model, context_window) = latest.optional()?.unwrap_or_default();

        Ok(RecordedUsage {
            started_at: self.record.started_at,
            model: redact_name(model),
            context_window,
            usage: load_usage(&self.conn)?,
        })
    }

    pub fn skipped_rows(&self) -> Result<SkippedRows, StoreError> {
        let count = |reason: SkipReason| {
            let mut stmt = self.conn.prepare(
                "SELECT kind, SUM(row_count) FROM skipped_rows WHERE reason = ?1 GROUP BY kind ORDER BY 2 DESC, kind",
            )?;
            let rows = stmt.query_map(params![reason.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<Vec<(String, u64)>, _>>()
        };
        let total = |rows: Vec<(String, u64)>| rows.into_iter().map(|(_, rows)| rows).sum();
        let unrecognized = count(SkipReason::Unrecognized)?;
        let named = unrecognized.into_iter().map(|(kind, rows)| UnrecognizedRows {
            kind: Redactor.redact_name(&kind),
            rows,
        });
        Ok(SkippedRows {
            unrecognized: named.collect(),
            other_unrecognized: total(count(SkipReason::OtherUnrecognized)?),
            invalid: total(count(SkipReason::Invalid)?),
        })
    }
}

fn provenance(row: &Row<'_>, column: usize) -> rusqlite::Result<Provenance> {
    let name: String = row.get(column)?;
    name.parse()
        .map_err(|unknown| rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(unknown)))
}

fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn sanitize_fts_query(raw: &str) -> Option<String> {
    let terms: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() { None } else { Some(terms.join(" ")) }
}

/// The query's trigrams, all of which an event must have. FTS5 leaves a NUL out of the index, and takes one
/// in a query for its end.
fn trigrams_of(query: &str) -> Option<String> {
    let chars: Vec<char> = query.chars().filter(|&c| c != '\0').collect();
    let trigrams = chars.windows(3).map(String::from_iter);
    let trigrams: Vec<String> = trigrams.map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect();
    if trigrams.is_empty() {
        None
    } else {
        Some(trigrams.join(" "))
    }
}

fn extract_snippet(redacted: &RedactedText, query: &str, radius: usize) -> RedactedText {
    let text = redacted.as_str();
    let lower_text = text.to_ascii_lowercase();
    let lower_q = query.to_ascii_lowercase();
    let match_byte = lower_text.find(&lower_q).or_else(|| {
        query
            .split_whitespace()
            .find_map(|tok| lower_text.find(&tok.to_ascii_lowercase()))
    });
    let center_char = match match_byte {
        Some(at) => text.char_indices().take_while(|&(i, _)| i < at).count(),
        None => 0,
    };
    // The snippet stays short however long the query is.
    let shown = query.chars().count().min(radius);
    let end = center_char.saturating_add(shown).saturating_add(radius);
    redacted.excerpt(center_char.saturating_sub(radius), end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use ctxctl_domain::{EffectStatus, REDACTED_MARKER, ReadCutoff, SessionKey, UnreadableCause};
    use serde_json::json;
    use tempfile::TempDir;

    use crate::ArchiveStore;
    use crate::testing::{FixedClock, agy_row, ingested, live, prompt_row, query, search};

    #[test]
    fn planted_secret_never_appears_in_db_search_read_or_inspect() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        let fixture = include_str!("../../../tests/fixtures/transcripts/claude_sample.jsonl");
        fs::write(&transcript, fixture).unwrap();

        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "sess-demo-1".into(),
            agent_id: None,
        };
        let clock = FixedClock(1_700_000_000);
        let outcome = store.ingest_session(&key, &transcript, &clock).unwrap();
        assert_eq!(outcome.new_events, 6);

        // Verify raw SQLite DB bytes never contain the planted secret.
        let db_bytes = fs::read(store.archive_path(&key)).unwrap();
        assert!(!String::from_utf8_lossy(&db_bytes).contains("BEARER_FAKE_SECRET_1234567890"));

        // Verify search, read, and inspect never expose the secret.
        let hits = search(&store, &key, &query("fn refresh", SearchMode::Literal));
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].snippet.as_str().contains("BEARER_FAKE_SECRET_1234567890"));
        assert!(hits[0].snippet.as_str().contains("[REDACTED]"));

        let archive = live(&store, &key);
        let page = archive.read_event(hits[0].event_seq, None, 4000).unwrap();
        if let ReadPayload::Text { text } = page.payload {
            let text = text.as_str();
            assert!(!text.contains("BEARER_FAKE_SECRET_1234567890"));
            assert!(text.contains("[REDACTED]"));
        } else {
            panic!("expected text payload");
        }

        let listed = archive.list_events(EventOrder::Heaviest, 10, usize::MAX).unwrap();
        assert!(!format!("{listed:?}").contains("BEARER_FAKE_SECRET_1234567890"));
        // Confirm tool_result correlated Read -> Confirmed.
        let trail = archive.artifact_trail().unwrap();
        assert_eq!(
            trail.entries,
            vec![ToolEffect::Read {
                path: "src/auth/token.rs".into(),
                status: EffectStatus::Confirmed,
            }]
        );
    }

    #[test]
    fn a_cutoff_hides_everything_the_session_did_after_it() {
        let write = |path: &str| {
            agy_row(json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "tool_calls": [
                {"name": "write_to_file", "args": {"TargetFile": path}}]}))
        };
        let compaction = agy_row(json!({"source": "SYSTEM", "type": "CHECKPOINT", "content": "summary of it all"}));
        let before = [prompt_row("please start early"), write("early.rs")].concat();
        let after = [compaction, prompt_row("please finish late"), write("late.rs")].concat();

        let tmp = TempDir::new().unwrap();
        let (whole, whole_key) = ingested(&tmp, "whole", &format!("{before}{after}"));
        let (stopped, stopped_key) = ingested(&tmp, "stopped", &before);
        let view = |store: &ArchiveStore, key: &SessionKey, cutoff| {
            let archive = store.archive_at(key, cutoff).unwrap().unwrap();
            let hits = [SearchMode::Literal, SearchMode::Fts]
                .map(|mode| archive.search(&query("please", mode), PolicyLimits::default()).unwrap());
            let reads: Vec<_> = (1..=5)
                .map(|seq| archive.read_event(EventSeq(seq), None, 4000).ok())
                .collect();
            format!(
                "{:#?}",
                (
                    hits,
                    reads,
                    archive.artifact_trail().unwrap(),
                    archive.event_counts().unwrap(),
                    archive.list_events(EventOrder::Oldest, 10, 120).unwrap(),
                    archive.load_human_quotes().unwrap(),
                    archive.load_redacted_events().unwrap(),
                    archive.recorded_usage().unwrap(),
                )
            )
        };

        let live = view(&whole, &whole_key, ReadCutoff::Live);
        assert!(live.contains("early") && live.contains("late"));
        assert_eq!(
            view(&whole, &whole_key, ReadCutoff::At(EventSeq(2))),
            view(&stopped, &stopped_key, ReadCutoff::Live)
        );
    }

    #[test]
    fn only_what_the_human_said_is_quoted() {
        let tmp = TempDir::new().unwrap();
        let rows = [
            prompt_row("fix the port"),
            agy_row(json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "content": "it is open"})),
            agy_row(json!({"source": "SYSTEM", "type": "USER_INPUT", "content": "you have mail"})),
        ];
        let (store, key) = ingested(&tmp, "session", &rows.concat());
        assert_eq!(
            live(&store, &key).load_human_quotes().unwrap(),
            [HumanQuote {
                seq: EventSeq(1),
                text: Redactor.redact("fix the port"),
            }]
        );
    }

    #[test]
    fn a_history_with_an_event_that_cannot_be_read_back_is_refused() {
        let tmp = TempDir::new().unwrap();
        let rows = [prompt_row("first"), prompt_row("second")];
        let (store, key) = ingested(&tmp, "session", &rows.concat());
        let [first, second] = &rows;
        let transcript = tmp.path().join("session.jsonl");
        let seq = EventSeq(2);
        let refused = |err: StoreError, cause| matches!(err, StoreError::Read(err) if err == ReadError::Unreadable { seq, cause });

        fs::write(&transcript, format!("{first}{}", "#".repeat(second.len()))).unwrap();
        let archive = live(&store, &key);
        let changed = UnreadableCause::TranscriptChanged;
        assert!(refused(archive.load_human_quotes().unwrap_err(), changed));
        assert!(refused(archive.load_redacted_events().unwrap_err(), changed));

        fs::remove_file(&transcript).unwrap();
        let gone = UnreadableCause::TranscriptUnavailable;
        assert!(refused(archive.read_event(seq, None, 4000).unwrap_err(), gone));
    }

    #[test]
    fn a_cursor_that_no_page_gave_is_refused() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("0123456789"));
        let archive = live(&store, &key);
        let read = |cursor: &str| archive.read_event(EventSeq(1), Some(cursor), 4);
        let page = archive.read_event(EventSeq(1), None, 4);
        let next = page.unwrap().next_cursor.map(ReadCursor::encode);
        assert_eq!(next, Some(format!("v{REDACTOR_VERSION}:4")));
        assert_eq!(read(&next.unwrap()).unwrap().next_cursor, Some(ReadCursor::at(8)));

        for (cursor, refusal) in [
            ("8", ReadError::InvalidCursor),
            (&format!("v{REDACTOR_VERSION}:10"), ReadError::InvalidCursor),
            (&format!("v{}:4", REDACTOR_VERSION - 1), ReadError::StaleCursor),
        ] {
            assert!(
                matches!(read(cursor), Err(StoreError::Read(err)) if err == refusal),
                "{cursor}"
            );
        }
    }

    #[test]
    fn a_full_text_search_finds_its_words_in_any_order_and_punctuation() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("the staging port is 48213"));
        for text in ["staging", "port staging", "port: (staging", "\"port\" -staging*"] {
            assert_eq!(search(&store, &key, &query(text, SearchMode::Fts)).len(), 1, "{text}");
        }
        for text in ["production", "staging production", "?!"] {
            assert_eq!(search(&store, &key, &query(text, SearchMode::Fts)), [], "{text}");
        }
    }

    #[test]
    fn a_search_gets_past_better_matches_that_others_wrote() {
        let tmp = TempDir::new().unwrap();
        let prompt = prompt_row("ask someone before you deploy this to production on a friday");
        let reply = json!({"type": "assistant", "message": {"role": "assistant", "content": "deploy"}});
        let transcript = format!("{prompt}{}", format!("{reply}\n").repeat(60));
        let (store, key) = ingested(&tmp, "session", &transcript);
        for mode in [SearchMode::Literal, SearchMode::Fts] {
            let from_human = SearchQuery {
                provenance: Some(vec![Provenance::Human]),
                limit: 1,
                ..query("deploy", mode)
            };
            assert_eq!(search(&store, &key, &from_human).len(), 1, "{mode:?}");
        }
    }

    #[test]
    fn a_literal_search_needs_enough_characters_for_the_index() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("run cargo fmt on ci"));
        assert_eq!(search(&store, &key, &query("fmt", SearchMode::Literal)).len(), 1);
        assert_eq!(search(&store, &key, &query("ci", SearchMode::Fts)).len(), 1);
        assert!(matches!(
            live(&store, &key).search(&query("ci", SearchMode::Literal), PolicyLimits::default()),
            Err(StoreError::Search(SearchError::LiteralQueryTooShort { min_chars: 3 }))
        ));
    }

    #[test]
    fn a_literal_search_gets_past_events_that_only_have_its_trigrams() {
        let tmp = TempDir::new().unwrap();
        let newer = prompt_row("cargo te, go test").repeat(50);
        let rows = [prompt_row("run cargo test"), newer];
        let (store, key) = ingested(&tmp, "session", &rows.concat());
        let one = SearchQuery {
            limit: 1,
            ..query("cargo test", SearchMode::Literal)
        };
        assert_eq!(search(&store, &key, &one)[0].event_seq, EventSeq(1));
    }

    #[test]
    fn a_literal_text_may_hold_a_quote_or_a_nul() {
        let tmp = TempDir::new().unwrap();
        let rows = [prompt_row("say \"hi\" twice"), prompt_row("PATH=/bin\0HOME=/root")];
        let (store, key) = ingested(&tmp, "session", &rows.concat());
        for (text, found) in [("\"hi\"", vec![1]), ("bin\0HOME", vec![2]), ("binHOME", vec![])] {
            let hits = search(&store, &key, &query(text, SearchMode::Literal));
            assert_eq!(
                hits.iter().map(|hit| hit.event_seq.0).collect::<Vec<_>>(),
                found,
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_search_returns_only_the_provenance_it_asks_for() {
        let tmp = TempDir::new().unwrap();
        let reply = agy_row(json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "content": "the port is open"}));
        let (store, key) = ingested(&tmp, "session", &format!("{}{reply}", prompt_row("which port?")));
        for provenance in [Provenance::Human, Provenance::Assistant] {
            let asked = SearchQuery {
                provenance: Some(vec![provenance]),
                ..query("port", SearchMode::Literal)
            };
            let hits = search(&store, &key, &asked);
            assert_eq!(hits.iter().map(|hit| hit.provenance).collect::<Vec<_>>(), [provenance]);
        }
    }

    #[test]
    fn a_stored_provenance_that_this_build_does_not_know_is_an_error_and_not_another_one() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("which port?"));
        let archive = live(&store, &key);
        archive
            .conn
            .execute("UPDATE main.events SET provenance = 'checkpoint'", [])
            .unwrap();

        let limits = PolicyLimits::default();
        let answers = [
            archive.search(&query("port", SearchMode::Literal), limits).err(),
            archive.read_event(EventSeq(1), None, 100).err(),
            archive.list_events(EventOrder::Oldest, 10, 100).err(),
            archive.load_redacted_events().err(),
        ];
        for refused in answers {
            let refused = refused.unwrap().to_string();
            assert!(refused.contains("checkpoint"), "{refused}");
        }
    }

    #[test]
    fn a_snippet_is_centered_on_the_match_and_marks_where_it_is_cut() {
        let snippet = |text: &str, query, radius| extract_snippet(&Redactor.redact(text), query, radius).into_inner();
        assert_eq!(snippet("the staging port", "staging", 200), "the staging port");

        let (before, after) = ("é".repeat(50), "ü".repeat(50));
        let cut = snippet(&format!("{before}Needle{after}"), "needle", 10);
        assert_eq!(cut, format!("…{}Needle{}…", "é".repeat(10), "ü".repeat(10)));

        let query = "x".repeat(50);
        let long = snippet(&format!("{before}{query}{after}"), &query, 10);
        assert_eq!(long, format!("…{}{}…", "é".repeat(10), "x".repeat(20)), "a long query");
    }

    #[test]
    fn events_are_listed_heaviest_first_or_in_the_order_they_happened() {
        let tmp = TempDir::new().unwrap();
        let rows: String = [10, 400, 200].map(|chars| prompt_row(&"x".repeat(chars))).concat();
        let (store, key) = ingested(&tmp, "session", &rows);
        let listed = |order| -> Vec<u64> {
            let events = live(&store, &key).list_events(order, 2, 120).unwrap();
            events.iter().map(|event| event.event_seq.0).collect()
        };
        assert_eq!(listed(EventOrder::Heaviest), [2, 3]);
        assert_eq!(listed(EventOrder::Oldest), [1, 2]);
    }

    #[test]
    fn a_secret_in_a_name_is_hidden_like_any_other_text() {
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        let rows = [
            json!({"type": "assistant", "message": {"role": "assistant", "id": "m1", "model": secret,
                "usage": {"input_tokens": 9},
                "content": [{"type": "tool_use", "id": "t1", "name": secret, "input": {"note": "walrus"}}]}}),
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "image", "source": {"media_type": secret}}]}}),
        ];
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(&transcript, rows.map(|row| format!("{row}\n")).concat()).unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        let archive = live(&store, &key);
        let read = |seq| archive.read_event(EventSeq(seq), None, 4000).unwrap();
        for answer in [
            format!("{:?}", search(&store, &key, &query("walrus", SearchMode::Fts))),
            format!("{:?}", archive.list_events(EventOrder::Oldest, 1, 120).unwrap()),
            format!("{:?}", read(1)),
            format!("{:?}", read(2)),
            format!("{:?}", archive.recorded_usage().unwrap()),
        ] {
            assert!(
                answer.contains(REDACTED_MARKER) && !answer.contains(&secret),
                "{answer}"
            );
        }
    }

    #[test]
    fn a_cutoff_shows_the_usage_and_the_confirmed_effects_of_that_moment() {
        let reply = |id: &str, model: &str, output: u64, content: serde_json::Value| {
            json!({"type": "assistant", "message": {"role": "assistant", "id": id, "model": model,
                "usage": {"input_tokens": 9, "output_tokens": output}, "content": [content]}})
        };
        let write = json!({"type": "tool_use", "id": "t1", "name": "Write", "input": {"file_path": "/repo/a.rs"}});
        let rows = [
            reply("m1", "claude-opus-5-5", 1, json!({"type": "text", "text": "on it"})),
            reply("m1", "claude-opus-5-5", 40, write),
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "written"}]}}),
            reply("m2", "claude-haiku-5-5", 7, json!({"type": "text", "text": "done"})),
        ];
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(&transcript, rows.map(|row| format!("{row}\n")).concat()).unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        use EffectStatus::{Attempted, Confirmed};
        for (seq, model, turns, output, status) in [
            (1, "claude-opus-5-5", 1, 1, None),
            (2, "claude-opus-5-5", 1, 40, Some(Attempted)),
            (3, "claude-opus-5-5", 1, 40, Some(Confirmed)),
            (4, "claude-haiku-5-5", 2, 47, Some(Confirmed)),
        ] {
            let archive = store.archive_at(&key, ReadCutoff::At(EventSeq(seq))).unwrap().unwrap();
            let recorded = archive.recorded_usage().unwrap();
            assert_eq!(recorded.model.unwrap().as_str(), model, "at {seq}");
            assert_eq!(
                (recorded.usage.turns, recorded.usage.cumulative().output_tokens),
                (turns, output),
                "at {seq}"
            );
            let path = "/repo/a.rs".to_string();
            let written = status.map(|status| ToolEffect::Create { path, status });
            assert_eq!(
                archive.artifact_trail().unwrap().entries,
                Vec::from_iter(written),
                "at {seq}"
            );
        }
    }

    #[test]
    fn a_query_can_only_reach_past_the_cutoff_in_an_index() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", "");
        let conn = live(&store, &key).conn;
        let mut unbounded = conn
            .prepare(
                "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type != 'shadow' AND name != 'sqlite_schema'
                 AND name NOT IN (SELECT name FROM sqlite_temp_schema) ORDER BY name",
            )
            .unwrap();
        let unbounded = unbounded.query_map([], |r| r.get::<_, String>(0)).unwrap();
        // `ingest_meta` holds where the last ingest stopped, which no query may show.
        assert_eq!(
            unbounded.collect::<Result<Vec<_>, _>>().unwrap(),
            ["events_fts", "events_trigram", "ingest_meta"]
        );
    }
}
