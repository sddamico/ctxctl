//! What an archive answers: searches, reads, `context_inspect`, the trail, the meter's inputs and the whole history.

use ctxctl_domain::{
    ArtifactTrail, CompactionGeneration, EventPayload, EventSeq, HumanQuote, InspectDetail, InspectEventItem,
    InspectReport, ModelCatalog, PolicyLimits, Provenance, REDACTOR_VERSION, ReadCursor, ReadCutoff, ReadError,
    ReadPage, RedactedText, SearchHit, SearchMode, SearchQuery, SessionKey, SessionUsage, ToolEffect,
};
use rusqlite::{OptionalExtension, params};

use crate::session_archive::{SessionArchive, load_ingest_meta};
use crate::source::read_redacted_event;
use crate::{ArchiveStore, StoreError};

#[derive(Clone, Debug)]
pub struct StoredRedactedEvent {
    pub seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<String>,
    pub text: RedactedText,
    pub is_compaction_boundary: bool,
}

#[derive(Clone, Debug)]
pub struct MeterInputs {
    pub started_at: u64,
    pub model: Option<String>,
    pub context_window: Option<u64>,
    pub usage: SessionUsage,
}

impl ArchiveStore {
    pub fn search(
        &self,
        key: &SessionKey,
        query: &SearchQuery,
        limits: PolicyLimits,
    ) -> Result<Vec<SearchHit>, StoreError> {
        if query.mode == SearchMode::Literal && query.query.chars().count() < limits.literal_min_chars {
            return Err(StoreError::Read(ReadError::LiteralQueryTooShort(
                limits.literal_min_chars,
            )));
        }
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(Vec::new());
        };
        let max_seq = cutoff_max_seq(query.cutoff);
        let candidate_limit = sql_limit(query.limit.max(1).saturating_mul(4));

        let candidate_seqs: Vec<u64> = match query.mode {
            SearchMode::Fts => {
                let Some(sanitized) = sanitize_fts_query(&query.query) else {
                    return Ok(Vec::new());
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

        let mut hits = Vec::new();
        let needle_lower = query.query.to_ascii_lowercase();
        for seq in candidate_seqs {
            if hits.len() >= query.limit {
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

            let (redacted, _) = read_redacted_event(&rec.transcript_path, rec.harness, off, len)?;
            if query.mode == SearchMode::Literal && !redacted.as_str().to_ascii_lowercase().contains(&needle_lower) {
                continue;
            }
            let snippet = extract_snippet(redacted.as_str(), &query.query, limits.snippet_radius_chars);
            hits.push(SearchHit {
                event_seq: EventSeq(seq),
                provenance: prov,
                tool_name,
                snippet,
                redacted_char_len: char_len,
            });
        }
        Ok(hits)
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
            return Err(StoreError::Read(ReadError::EventNotFound(seq)));
        }
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Err(StoreError::Read(ReadError::EventNotFound(seq)));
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
            .ok_or(StoreError::Read(ReadError::EventNotFound(seq)))?;

        let char_offset = match cursor {
            Some(c) => ReadCursor::decode(c, REDACTOR_VERSION)?.char_offset,
            None => 0,
        };
        let (off, len, prov_s, tool_name) = row;
        let provenance = Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed);
        let (redacted, payload) = read_redacted_event(&rec.transcript_path, rec.harness, off, len)?;
        let total_chars = redacted.char_len();

        let (sliced_payload, next_cursor) = match payload {
            EventPayload::Text { .. } => {
                let (text, next) = page(&redacted, char_offset, max_chars);
                (EventPayload::Text { text }, next)
            }
            EventPayload::Truncated { original_bytes, .. } => {
                let (preview, next) = page(&redacted, char_offset, max_chars);
                (
                    EventPayload::Truncated {
                        preview,
                        original_bytes,
                    },
                    next,
                )
            }
            other @ (EventPayload::Image { .. } | EventPayload::Binary { .. } | EventPayload::Unknown { .. }) => {
                (other, None)
            }
        };

        Ok(ReadPage {
            event_seq: seq,
            provenance,
            tool_name,
            payload: sliced_payload,
            total_chars,
            next_cursor,
        })
    }

    pub fn artifact_trail(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<ArtifactTrail, StoreError> {
        let Some(archive) = self.open_archive(key)? else {
            return Ok(ArtifactTrail::default());
        };
        archive.artifact_trail(cutoff)
    }

    pub fn inspect(
        &self,
        key: &SessionKey,
        detail: InspectDetail,
        limit: usize,
        cutoff: ReadCutoff,
        catalog: &ModelCatalog,
    ) -> Result<InspectReport, StoreError> {
        let Some(archive) = self.open_archive(key)? else {
            return Ok(InspectReport {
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
                artifact_trail: None,
                trail_omitted: None,
                workspace_snapshot: None,
            });
        };
        let SessionArchive { record: rec, conn } = &archive;
        let meta = load_ingest_meta(conn)?;
        let max_seq = cutoff_max_seq(cutoff);

        let total_events: usize =
            conn.query_row("SELECT COUNT(*) FROM events WHERE seq <= ?1", params![max_seq], |r| {
                r.get(0)
            })?;
        let indexed_through: Option<EventSeq> = conn
            .query_row("SELECT MAX(seq) FROM events WHERE seq <= ?1", params![max_seq], |r| {
                r.get::<_, Option<u64>>(0)
            })?
            .map(EventSeq);

        // Active estimated tokens count only events since the latest compaction boundary within cutoff.
        let latest_compact_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE is_compaction_boundary = 1 AND seq <= ?1",
            params![max_seq],
            |r| r.get(0),
        )?;
        let estimated_active_tokens: u64 = conn.query_row(
            "SELECT COALESCE(SUM(est_tokens), 0) FROM events WHERE seq >= ?1 AND seq <= ?2",
            params![latest_compact_seq, max_seq],
            |r| r.get(0),
        )?;
        let compaction_gen: u32 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE is_compaction_boundary = 1 AND seq <= ?1",
            params![max_seq],
            |r| r.get(0),
        )?;

        let (model, context_window, last_usage, estimated_cost_usd) = if let Some(m) = meta {
            let spec = m.model.as_deref().and_then(|name| catalog.lookup(name));
            let win = m.context_window.or_else(|| spec.map(|s| s.context_window));
            let cost = spec.map(|s| s.estimate_cost_usd(m.usage.cumulative));
            (m.model, win, m.usage.last(), cost)
        } else {
            (None, None, None, None)
        };

        let items = match detail {
            InspectDetail::Largest | InspectDetail::Turns => {
                let order = if detail == InspectDetail::Largest {
                    "est_tokens DESC, seq DESC"
                } else {
                    "seq ASC"
                };
                let sql = format!(
                    "SELECT seq, source_offset, source_len, provenance, tool_name, est_tokens
                     FROM events WHERE seq <= ?1 ORDER BY {order} LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![max_seq, sql_limit(limit)], |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, u64>(1)?,
                        r.get::<_, u64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, u64>(5)?,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    let (seq, off, len, prov_s, tool_name, est_tokens) = row?;
                    let preview = match read_redacted_event(&rec.transcript_path, rec.harness, off, len) {
                        Ok((rt, _)) => {
                            let (slice, _) = rt.slice_chars(0, 120);
                            slice.replace('\n', " ")
                        }
                        Err(_) => "[source unavailable]".to_string(),
                    };
                    out.push(InspectEventItem {
                        event_seq: EventSeq(seq),
                        provenance: Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed),
                        tool_name,
                        est_tokens,
                        preview,
                    });
                }
                out
            }
            InspectDetail::Summary | InspectDetail::Trail => Vec::new(),
        };

        let (artifact_trail, trail_omitted, workspace_snapshot) = if detail == InspectDetail::Trail {
            let full_trail = archive.artifact_trail(cutoff)?;
            // Prioritize all mutations (up to max(limit, 200)) while bounding high-volume reads/execs
            // so `context_inspect(detail="trail")` stays compact under harness tool-output caps.
            let max_mutations = limit.max(200);
            let max_reads = limit.min(30);
            let max_execs = limit.min(15);
            let (bounded, omitted) = full_trail.bounded(max_mutations, max_reads, max_execs);
            (
                Some(bounded),
                (!omitted.is_empty()).then_some(omitted),
                self.latest_workspace_snapshot(key, None)?,
            )
        } else {
            (None, None, None)
        };

        Ok(InspectReport {
            indexed_through,
            total_events,
            compaction_generation: CompactionGeneration(compaction_gen),
            model,
            last_usage,
            context_window,
            compaction_limit: None,
            estimated_active_tokens,
            estimated_cost_usd,
            items,
            artifact_trail,
            trail_omitted,
            workspace_snapshot,
        })
    }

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
            if let Ok((text, _)) = read_redacted_event(&rec.transcript_path, rec.harness, off, len) {
                out.push(HumanQuote {
                    seq: EventSeq(seq),
                    text,
                });
            }
        }
        Ok(out)
    }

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
            "SELECT seq, source_offset, source_len, provenance, tool_name, is_compaction_boundary
             FROM events WHERE seq <= ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![max_seq], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)? != 0,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, off, len, prov_s, tool_name, is_compact) = row?;
            let prov = Provenance::parse(&prov_s).unwrap_or(Provenance::Unattributed);
            if let Ok((text, _)) = read_redacted_event(&rec.transcript_path, rec.harness, off, len) {
                out.push(StoredRedactedEvent {
                    seq: EventSeq(seq),
                    provenance: prov,
                    tool_name,
                    text,
                    is_compaction_boundary: is_compact,
                });
            }
        }
        Ok(out)
    }

    pub fn load_meter_inputs(&self, key: &SessionKey) -> Result<Option<MeterInputs>, StoreError> {
        let Some(SessionArchive { record: rec, conn }) = self.open_archive(key)? else {
            return Ok(None);
        };
        let Some(meta) = load_ingest_meta(&conn)? else {
            return Ok(None);
        };
        Ok(Some(MeterInputs {
            started_at: rec.started_at,
            model: meta.model,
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
fn page(text: &RedactedText, char_offset: usize, max_chars: usize) -> (String, Option<String>) {
    let (slice, next) = text.slice_chars(char_offset, max_chars.max(1));
    (
        slice.to_string(),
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

fn extract_snippet(text: &str, query: &str, radius: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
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
    let start = center_char.saturating_sub(radius);
    let end = center_char
        .saturating_add(query.chars().count())
        .saturating_add(radius)
        .min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars.get(start..end).unwrap_or_default());
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use ctxctl_domain::{EffectStatus, IngestState, Redactor};
    use serde_json::json;
    use tempfile::TempDir;

    use crate::testing::{FixedClock, agy_row, ingested, prompt_row, query, search};

    #[test]
    fn planted_secret_never_appears_in_db_search_read_or_inspect() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        let fixture = include_str!("../../../tests/fixtures/claude_sample.jsonl");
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
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].snippet.contains("BEARER_FAKE_SECRET_1234567890"));
        assert!(hits[0].snippet.contains("[REDACTED]"));

        let page = store
            .read_event(&key, hits[0].event_seq, None, 4000, ReadCutoff::Live)
            .unwrap();
        if let EventPayload::Text { text } = page.payload {
            assert!(!text.contains("BEARER_FAKE_SECRET_1234567890"));
            assert!(text.contains("[REDACTED]"));
        } else {
            panic!("expected text payload");
        }

        let report = store
            .inspect(&key, InspectDetail::Largest, 10, ReadCutoff::Live, &ModelCatalog)
            .unwrap();
        for item in &report.items {
            assert!(!item.preview.contains("BEARER_FAKE_SECRET_1234567890"));
        }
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
                    store
                        .inspect(key, InspectDetail::Turns, 10, cutoff, &ModelCatalog)
                        .unwrap(),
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
            Err(StoreError::Read(ReadError::LiteralQueryTooShort(3)))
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
        assert_eq!(extract_snippet("the staging port", "staging", 200), "the staging port");

        let (before, after) = ("é".repeat(50), "ü".repeat(50));
        let snippet = extract_snippet(&format!("{before}Needle{after}"), "needle", 10);
        assert_eq!(snippet, format!("…{}Needle{}…", "é".repeat(10), "ü".repeat(10)));
    }

    #[test]
    fn inspect_lists_the_heaviest_events_or_all_in_the_order_they_happened() {
        let tmp = TempDir::new().unwrap();
        let rows: String = [10, 400, 200].map(|chars| prompt_row(&"x".repeat(chars))).concat();
        let (store, key) = ingested(&tmp, "session", &rows);
        let listed = |detail| -> Vec<u64> {
            let report = store.inspect(&key, detail, 2, ReadCutoff::Live, &ModelCatalog).unwrap();
            report.items.iter().map(|item| item.event_seq.0).collect()
        };
        assert_eq!(listed(InspectDetail::Largest), [2, 3]);
        assert_eq!(listed(InspectDetail::Turns), [1, 2]);
    }

    #[test]
    fn empty_claude_tool_result_confirms_write_and_trail_inspect_bounds_reads_execs() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude_confirm.jsonl");
        let mut lines = String::new();
        lines.push_str("{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"repl_1\",\"name\":\"Write\",\"input\":{\"file_path\":\"src/new_file.rs\"}}]}}\n");
        lines.push_str("{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"repl_1\",\"content\":\"\",\"is_error\":false}]}}\n");
        for i in 0..45 {
            lines.push_str(&format!(
                "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"r_{i}\",\"name\":\"Read\",\"input\":{{\"file_path\":\"src/r_{i}.rs\"}}}}]}}}}\n"
            ));
        }
        fs::write(&transcript, lines).unwrap();

        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "s-confirm".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        let report = store
            .inspect(&key, InspectDetail::Trail, 10, ReadCutoff::Live, &ModelCatalog)
            .unwrap();
        let trail = report.artifact_trail.unwrap();
        assert!(trail.entries.contains(&ToolEffect::Create {
            path: "src/new_file.rs".into(),
            status: EffectStatus::Confirmed,
        }));
        let omitted = report.trail_omitted.expect("expected read omissions");
        assert_eq!(omitted.mutations, 0);
        assert_eq!(omitted.reads, 35);
    }
}
