//! What an archive holds: searches, reads, lists and counts of its events, the trail and the usage it recorded.

use ctxctl_domain::{
    ArtifactTrail, CompactionGeneration, EventPreview, EventSeq, EventSummary, HumanQuote, PolicyLimits, Provenance,
    REDACTOR_VERSION, ReadCursor, ReadCutoff, ReadError, ReadPage, ReadPayload, RedactedText, SearchError, SearchHit,
    SearchMode, SearchQuery, SearchResults, SessionKey, SessionUsage, ToolEffect,
};
use rusqlite::{OptionalExtension, params};

use crate::session_archive::{SessionArchive, load_ingest_meta};
use crate::source::{EventKind, read_redacted_event, redact_name};
use crate::{ArchiveStore, StoreError};

#[derive(Clone, Debug)]
pub struct StoredRedactedEvent {
    pub seq: EventSeq,
    pub provenance: Provenance,
    pub text: RedactedText,
    pub is_compaction_boundary: bool,
}

/// What the transcript says about its model and tokens.
#[derive(Clone, Debug)]
pub struct RecordedUsage {
    pub started_at: u64,
    pub model: Option<RedactedText>,
    pub context_window: Option<u64>,
    pub usage: SessionUsage,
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

impl ArchiveStore {
    /// The best matches first.
    pub fn search(
        &self,
        key: &SessionKey,
        query: &SearchQuery,
        limits: PolicyLimits,
    ) -> Result<SearchResults, StoreError> {
        let min_chars = limits.literal_min_chars;
        if query.mode == SearchMode::Literal && query.query.chars().count() < min_chars {
            return Err(SearchError::LiteralQueryTooShort { min_chars }.into());
        }
        let mut results = SearchResults::default();
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(results);
        };
        let max_seq = cutoff_max_seq(query.cutoff);
        let candidate_limit = sql_limit(query.limit.max(1).saturating_mul(4));

        let candidate_seqs: Vec<u64> = match query.mode {
            SearchMode::Fts => {
                let Some(sanitized) = sanitize_fts_query(&query.query) else {
                    return Ok(results);
                };
                let mut stmt = conn.prepare(
                    "SELECT rowid FROM events_fts
                     WHERE events_fts MATCH ?1 AND rowid <= ?2
                     ORDER BY bm25(events_fts) LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![sanitized, max_seq, candidate_limit], |r| r.get(0))?;
                rows.collect::<Result<_, _>>()?
            }
            SearchMode::Literal => {
                let escaped = format!("\"{}\"", query.query.replace('"', "\"\""));
                let mut stmt = conn.prepare(
                    "SELECT rowid FROM events_trigram
                     WHERE events_trigram MATCH ?1 AND rowid <= ?2
                     ORDER BY rowid DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![escaped, max_seq, candidate_limit], |r| r.get(0))?;
                rows.collect::<Result<_, _>>()?
            }
        };

        let needle_lower = query.query.to_ascii_lowercase();
        for seq in candidate_seqs {
            if results.hits.len() >= query.limit {
                break;
            }
            let row = conn
                .query_row(
                    "SELECT source_offset, source_len, provenance, tool_name, redacted_char_len
                     FROM events WHERE seq = ?1 AND seq <= ?2",
                    params![seq, max_seq],
                    |r| {
                        Ok((
                            r.get::<_, u64>(0)?,
                            r.get::<_, u64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, usize>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((off, len, prov_s, tool_name, char_len)) = row else {
                continue;
            };
            let prov = Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed);
            if let Some(allowed) = &query.provenance
                && !allowed.contains(&prov)
            {
                continue;
            }

            let Ok((redacted, _)) = read_redacted_event(&rec, EventSeq(seq), off, len) else {
                results.unreadable = results.unreadable.saturating_add(1);
                continue;
            };
            if query.mode == SearchMode::Literal && !redacted.as_str().to_ascii_lowercase().contains(&needle_lower) {
                continue;
            }
            let snippet = extract_snippet(&redacted, &query.query, limits.snippet_radius_chars);
            results.hits.push(SearchHit {
                event_seq: EventSeq(seq),
                provenance: prov,
                tool_name: redact_name(tool_name),
                snippet,
                redacted_char_len: char_len,
            });
        }
        Ok(results)
    }

    pub fn read_event(
        &self,
        key: &SessionKey,
        seq: EventSeq,
        cursor: Option<&str>,
        max_chars: usize,
        cutoff: ReadCutoff,
    ) -> Result<ReadPage, StoreError> {
        if let ReadCutoff::At(max_seq) = cutoff
            && seq > max_seq
        {
            return Err(ReadError::EventNotFound(seq).into());
        }
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Err(ReadError::EventNotFound(seq).into());
        };
        let row = conn
            .query_row(
                "SELECT source_offset, source_len, provenance, tool_name FROM events WHERE seq = ?1",
                params![seq.0],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, u64>(1)?,
                        r.get::<_, String>(2)?,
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
        let (off, len, prov_s, tool_name) = row;
        let provenance = Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed);
        let (redacted, kind) = read_redacted_event(&rec, seq, off, len)?;
        if char_offset > 0 && char_offset >= redacted.char_len() {
            return Err(ReadError::InvalidCursor.into());
        }
        let (payload, next_cursor) = match kind {
            EventKind::Text => {
                let (text, next) = page(&redacted, char_offset, max_chars);
                (ReadPayload::Text { text }, next)
            }
            EventKind::Truncated { original_bytes } => {
                let (preview, next) = page(&redacted, char_offset, max_chars);
                (
                    ReadPayload::Truncated {
                        preview,
                        original_bytes,
                    },
                    next,
                )
            }
            EventKind::Image { media_type } => (ReadPayload::Image { media_type }, None),
        };

        Ok(ReadPage {
            event_seq: seq,
            provenance,
            tool_name: redact_name(tool_name),
            payload,
            total_chars: redacted.char_len(),
            next_cursor,
        })
    }

    pub fn artifact_trail(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<ArtifactTrail, StoreError> {
        let Some(archive) = self.open_archive(key)? else {
            return Ok(ArtifactTrail::default());
        };
        archive.artifact_trail(cutoff)
    }

    pub fn event_counts(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<EventCounts, StoreError> {
        let Some(SessionArchive { conn, .. }) = self.open_archive(key)? else {
            return Ok(EventCounts::default());
        };
        let counts = conn.query_row(
            "SELECT MAX(seq), COUNT(*), COUNT(*) FILTER (WHERE is_compaction_boundary = 1),
                    COALESCE(SUM(est_tokens) FILTER (WHERE seq >= (
                        SELECT COALESCE(MAX(seq), 0) FROM events WHERE is_compaction_boundary = 1 AND seq <= ?1
                    )), 0)
             FROM events WHERE seq <= ?1",
            params![cutoff_max_seq(cutoff)],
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
        key: &SessionKey,
        order: EventOrder,
        limit: usize,
        preview_chars: usize,
        cutoff: ReadCutoff,
    ) -> Result<Vec<EventSummary>, StoreError> {
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(Vec::new());
        };
        let order = match order {
            EventOrder::Heaviest => "est_tokens DESC, seq DESC",
            EventOrder::Oldest => "seq ASC",
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT seq, source_offset, source_len, provenance, tool_name, est_tokens
             FROM events WHERE seq <= ?1 ORDER BY {order} LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![cutoff_max_seq(cutoff), sql_limit(limit)], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, u64>(5)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, off, len, prov_s, tool_name, est_tokens) = row?;
            let preview = match read_redacted_event(&rec, EventSeq(seq), off, len) {
                Ok((text, _)) => EventPreview::Text(text.slice_chars(0, preview_chars).0.on_one_line()),
                Err(_) => EventPreview::SourceUnavailable,
            };
            Ok(EventSummary {
                event_seq: EventSeq(seq),
                provenance: Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed),
                tool_name: redact_name(tool_name),
                est_tokens,
                preview,
            })
        })
        .collect()
    }

    /// Fails if any of them can't be read back, because the eval would then measure an incomplete history.
    pub fn load_human_quotes(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<Vec<HumanQuote>, StoreError> {
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(Vec::new());
        };
        let max_seq = cutoff_max_seq(cutoff);
        let mut stmt = conn.prepare(
            "SELECT seq, source_offset, source_len FROM events
             WHERE provenance = 'human' AND seq <= ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![max_seq], |r| {
            Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, off, len) = row?;
            let seq = EventSeq(seq);
            let (text, _) = read_redacted_event(&rec, seq, off, len)?;
            out.push(HumanQuote { seq, text });
        }
        Ok(out)
    }

    /// Fails if any of them can't be read back, because the eval would then measure an incomplete history.
    pub fn load_redacted_events(
        &self,
        key: &SessionKey,
        cutoff: ReadCutoff,
    ) -> Result<Vec<StoredRedactedEvent>, StoreError> {
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(Vec::new());
        };
        let max_seq = cutoff_max_seq(cutoff);
        let mut stmt = conn.prepare(
            "SELECT seq, source_offset, source_len, provenance, is_compaction_boundary
             FROM events WHERE seq <= ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![max_seq], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, off, len, prov_s, is_compact) = row?;
            let prov = Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed);
            let seq = EventSeq(seq);
            let (text, _) = read_redacted_event(&rec, seq, off, len)?;
            out.push(StoredRedactedEvent {
                seq,
                provenance: prov,
                text,
                is_compaction_boundary: is_compact,
            });
        }
        Ok(out)
    }

    /// `None` when the session went on after the cutoff, because the archive keeps only the latest totals.
    pub fn recorded_usage(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<Option<RecordedUsage>, StoreError> {
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(None);
        };
        let meta = load_ingest_meta(&conn)?.filter(|meta| match cutoff {
            ReadCutoff::Live => true,
            ReadCutoff::At(seq) => meta.last_seq <= seq.0,
        });
        Ok(meta.map(|meta| RecordedUsage {
            started_at: rec.started_at,
            model: redact_name(meta.model),
            context_window: meta.context_window,
            usage: meta.usage,
        }))
    }
}

impl SessionArchive {
    fn artifact_trail(&self, cutoff: ReadCutoff) -> Result<ArtifactTrail, StoreError> {
        let max_seq = cutoff_max_seq(cutoff);
        let mut stmt = self
            .conn
            .prepare("SELECT effect_json FROM events WHERE seq <= ?1 ORDER BY seq ASC")?;
        let rows = stmt.query_map(params![max_seq], |r| r.get::<_, String>(0))?;
        let mut effects = Vec::new();
        for row in rows {
            let list: Vec<ToolEffect> = serde_json::from_str(&row?)?;
            effects.extend(list);
        }
        Ok(ArtifactTrail::fold(effects))
    }
}

/// The part of the text that starts at `char_offset`, and the cursor for what follows it.
fn page(text: &RedactedText, char_offset: usize, max_chars: usize) -> (RedactedText, Option<String>) {
    let (slice, next) = text.slice_chars(char_offset, max_chars.max(1));
    (
        slice,
        next.map(|off| {
            ReadCursor {
                redactor_version: REDACTOR_VERSION,
                char_offset: off,
            }
            .encode()
        }),
    )
}

fn cutoff_max_seq(cutoff: ReadCutoff) -> i64 {
    match cutoff {
        ReadCutoff::Live => i64::MAX,
        ReadCutoff::At(seq) => i64::try_from(seq.0).unwrap_or(i64::MAX),
    }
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
    let end = center_char.saturating_add(query.chars().count()).saturating_add(radius);
    redacted.excerpt(center_char.saturating_sub(radius), end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use ctxctl_domain::{EffectStatus, IngestState, REDACTED_MARKER, Redactor, UnreadableCause};
    use serde_json::json;
    use tempfile::TempDir;

    use crate::testing::{FixedClock, agy_row, ingested, prompt_row, query, search};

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
        assert_eq!(outcome.state, IngestState::Synced);
        assert_eq!(outcome.new_events, 6);

        // Verify raw SQLite DB bytes never contain the planted secret.
        let rec = store.get_session(&key).unwrap().unwrap();
        let db_bytes = fs::read(store.session_db_path(&rec.db_file)).unwrap();
        assert!(!String::from_utf8_lossy(&db_bytes).contains("BEARER_FAKE_SECRET_1234567890"));

        // Verify search, read, and inspect never expose the secret.
        let hits = store
            .search(
                &key,
                &SearchQuery {
                    query: "fn refresh".into(),
                    mode: SearchMode::Literal,
                    provenance: None,
                    limit: 5,
                    cutoff: ReadCutoff::Live,
                },
                PolicyLimits::default(),
            )
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].snippet.as_str().contains("BEARER_FAKE_SECRET_1234567890"));
        assert!(hits[0].snippet.as_str().contains("[REDACTED]"));

        let page = store
            .read_event(&key, hits[0].event_seq, None, 4000, ReadCutoff::Live)
            .unwrap();
        if let ReadPayload::Text { text } = page.payload {
            let text = text.as_str();
            assert!(!text.contains("BEARER_FAKE_SECRET_1234567890"));
            assert!(text.contains("[REDACTED]"));
        } else {
            panic!("expected text payload");
        }

        let listed = store
            .list_events(&key, EventOrder::Heaviest, 10, usize::MAX, ReadCutoff::Live)
            .unwrap();
        assert!(!format!("{listed:?}").contains("BEARER_FAKE_SECRET_1234567890"));
        // Confirm tool_result correlated Read -> Confirmed.
        let trail = store.artifact_trail(&key, ReadCutoff::Live).unwrap();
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
            let hits = [SearchMode::Literal, SearchMode::Fts].map(|mode| {
                let query = query("please", mode);
                search(store, key, &SearchQuery { cutoff, ..query })
            });
            let reads: Vec<_> = (1..=5)
                .map(|seq| store.read_event(key, EventSeq(seq), None, 4000, cutoff).ok())
                .collect();
            format!(
                "{:#?}",
                (
                    hits,
                    reads,
                    store.artifact_trail(key, cutoff).unwrap(),
                    store.event_counts(key, cutoff).unwrap(),
                    store.list_events(key, EventOrder::Oldest, 10, 120, cutoff).unwrap(),
                    store.load_human_quotes(key, cutoff).unwrap(),
                    store.load_redacted_events(key, cutoff).unwrap(),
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
            store.load_human_quotes(&key, ReadCutoff::Live).unwrap(),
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
        let live = ReadCutoff::Live;
        let changed = UnreadableCause::TranscriptChanged;
        assert!(refused(store.load_human_quotes(&key, live).unwrap_err(), changed));
        assert!(refused(store.load_redacted_events(&key, live).unwrap_err(), changed));

        fs::remove_file(&transcript).unwrap();
        let gone = UnreadableCause::TranscriptUnavailable;
        assert!(refused(
            store.read_event(&key, seq, None, 4000, live).unwrap_err(),
            gone
        ));
    }

    #[test]
    fn a_cursor_that_no_page_gave_is_refused() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("0123456789"));
        let read = |cursor: &str| store.read_event(&key, EventSeq(1), Some(cursor), 4, ReadCutoff::Live);
        let next = store
            .read_event(&key, EventSeq(1), None, 4, ReadCutoff::Live)
            .unwrap()
            .next_cursor;
        assert_eq!(next, Some(format!("v{REDACTOR_VERSION}:4")));
        assert_eq!(
            read(&next.unwrap()).unwrap().next_cursor,
            Some(format!("v{REDACTOR_VERSION}:8"))
        );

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
    fn a_literal_search_needs_enough_characters_for_the_index() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("run cargo fmt on ci"));
        assert_eq!(search(&store, &key, &query("fmt", SearchMode::Literal)).len(), 1);
        assert_eq!(search(&store, &key, &query("ci", SearchMode::Fts)).len(), 1);
        assert!(matches!(
            store.search(&key, &query("ci", SearchMode::Literal), PolicyLimits::default()),
            Err(StoreError::Search(SearchError::LiteralQueryTooShort { min_chars: 3 }))
        ));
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
    fn a_snippet_is_centered_on_the_match_and_marks_where_it_is_cut() {
        let snippet = |text: &str, query, radius| extract_snippet(&Redactor.redact(text), query, radius).into_inner();
        assert_eq!(snippet("the staging port", "staging", 200), "the staging port");

        let (before, after) = ("é".repeat(50), "ü".repeat(50));
        let cut = snippet(&format!("{before}Needle{after}"), "needle", 10);
        assert_eq!(cut, format!("…{}Needle{}…", "é".repeat(10), "ü".repeat(10)));
    }

    #[test]
    fn events_are_listed_heaviest_first_or_in_the_order_they_happened() {
        let tmp = TempDir::new().unwrap();
        let rows: String = [10, 400, 200].map(|chars| prompt_row(&"x".repeat(chars))).concat();
        let (store, key) = ingested(&tmp, "session", &rows);
        let listed = |order| -> Vec<u64> {
            let events = store.list_events(&key, order, 2, 120, ReadCutoff::Live).unwrap();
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

        let live = ReadCutoff::Live;
        let read = |seq| store.read_event(&key, EventSeq(seq), None, 4000, live).unwrap();
        for answer in [
            format!("{:?}", search(&store, &key, &query("walrus", SearchMode::Fts))),
            format!(
                "{:?}",
                store.list_events(&key, EventOrder::Oldest, 1, 120, live).unwrap()
            ),
            format!("{:?}", read(1)),
            format!("{:?}", read(2)),
            format!("{:?}", store.recorded_usage(&key, live).unwrap()),
        ] {
            assert!(
                answer.contains(REDACTED_MARKER) && !answer.contains(&secret),
                "{answer}"
            );
        }
    }

    #[test]
    fn a_cutoff_hides_usage_that_counts_what_came_after_it() {
        let reply = |id: &str| {
            json!({"type": "assistant", "message": {"role": "assistant", "id": id, "model": "claude-opus-5-5",
                "usage": {"input_tokens": 9}, "content": [{"type": "text", "text": "done"}]}})
        };
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        fs::write(&transcript, format!("{}\n{}\n", reply("m1"), reply("m2"))).unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        for (cutoff, known) in [
            (ReadCutoff::At(EventSeq(1)), false),
            (ReadCutoff::At(EventSeq(2)), true),
            (ReadCutoff::Live, true),
        ] {
            assert_eq!(
                store.recorded_usage(&key, cutoff).unwrap().is_some(),
                known,
                "{cutoff:?}"
            );
        }
    }
}
