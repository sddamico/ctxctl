//! Indexes a transcript's new rows into its session's archive.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use ctxctl_domain::{
    Clock, EventSeq, IngestState, Redactor, ReplyUsage, SessionKey, ToolEffect, UsageSnapshot, estimate_tokens,
};
use ctxctl_transcript::{EventPayload, Facts, ParseOutcome, ToolOutcome, parse_line};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::connection::{begin_write, open_conn};
use crate::session_archive::{init_session_db, load_ingest_meta, reset_session_db};
use crate::source::{file_identity, hash_prefix_before_offset};
use crate::{ArchiveStore, StoreError};

#[derive(Clone, Debug)]
pub struct IngestOutcome {
    pub state: IngestState,
    pub indexed_through: Option<EventSeq>,
    pub new_events: usize,
}

impl ArchiveStore {
    /// Incrementally ingest new complete JSONL lines from `transcript_path` into the session's archive.
    pub fn ingest_session(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
    ) -> Result<IngestOutcome, StoreError> {
        if !transcript_path.exists() {
            return Err(StoreError::TranscriptNotFound(key.canonical_id()));
        }

        let mut conn = open_conn(&self.archive_path(key))?;
        // Lock before reading the checkpoint or the transcript's length: an ingest that waits here
        // must continue from what the one before it wrote.
        let tx = begin_write(&mut conn)?;
        init_session_db(&tx)?;

        let mut file = File::open(transcript_path)?;
        let meta = file.metadata()?;
        let file_len = meta.len();
        let (file_dev, file_ino) = file_identity(&meta);

        let mut reset_reason: Option<IngestState> = None;
        let existing = load_ingest_meta(&tx)?;
        let is_new = existing.is_none();

        let (mut byte_offset, mut last_seq, mut compaction_gen) = if let Some(m) = existing {
            if m.transcript_path != transcript_path.to_string_lossy()
                || m.file_dev != file_dev
                || m.file_ino != file_ino
                || file_len < m.byte_offset
            {
                reset_reason = Some(IngestState::RotatedOrTruncated);
                (0u64, 0u64, 0u32)
            } else {
                let current_hash = hash_prefix_before_offset(transcript_path, m.byte_offset)?;
                if current_hash != m.pre_offset_hash {
                    reset_reason = Some(IngestState::Forked);
                    (0u64, 0u64, 0u32)
                } else {
                    (m.byte_offset, m.last_seq, m.compaction_gen)
                }
            }
        } else {
            (0u64, 0u64, 0u32)
        };

        if reset_reason.is_some() {
            reset_session_db(&tx)?;
        }
        let mut latest = LatestFacts::load(&tx)?;

        file.seek(SeekFrom::Start(byte_offset))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)?;

        let mut new_events = 0usize;
        let mut saw_partial = false;
        let redactor = Redactor;

        for line in buf.split_inclusive(|&b| b == b'\n') {
            let Some(line_bytes) = line.strip_suffix(b"\n") else {
                // Trailing bytes without newline: leave byte_offset before this incomplete line.
                saw_partial = true;
                break;
            };
            let line_start = byte_offset;
            byte_offset = byte_offset.saturating_add(line.len() as u64);

            let Ok(line_str) = std::str::from_utf8(line_bytes) else {
                continue;
            };
            let (event, facts) = match parse_line(key.harness(), line_str) {
                Ok(ParseOutcome::Event(event, facts)) => (Some(event), facts),
                Ok(ParseOutcome::Facts(facts)) => (None, facts),
                Ok(ParseOutcome::Bookkeeping | ParseOutcome::Unrecognized { .. }) | Err(_) => continue,
            };

            if event.is_some() {
                last_seq = last_seq.saturating_add(1);
                new_events = new_events.saturating_add(1);
            }
            for confirmation in &facts.confirmations {
                match confirmation.outcome {
                    ToolOutcome::Succeeded => confirm_tool_call(&tx, &confirmation.call_id, last_seq)?,
                    ToolOutcome::Failed | ToolOutcome::Unknown => {}
                }
            }
            latest.record(&tx, last_seq, facts)?;

            let Some(event) = event else { continue };
            if event.is_compaction_boundary {
                compaction_gen = compaction_gen.saturating_add(1);
            }
            let redacted = redactor.redact(&event.text);
            let char_len = redacted.char_len();
            let est_tokens = estimate_tokens(char_len);
            let (call_ids, effects): (Vec<Option<String>>, Vec<ToolEffect>) = event
                .tool_effects
                .into_iter()
                .map(|(call_id, effect)| (call_id, effect.redacted(redactor)))
                .unzip();
            let effect_json = serde_json::to_string(&effects)?;

            tx.execute(
                "INSERT INTO events (seq, source_offset, source_len, provenance, tool_name, est_tokens, redacted_char_len, is_compaction_boundary, payload_kind, effect_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    last_seq,
                    line_start,
                    line_bytes.len(),
                    event.provenance.as_str(),
                    event.tool_name,
                    est_tokens,
                    char_len,
                    i64::from(event.is_compaction_boundary),
                    payload_kind_str(&event.payload),
                    effect_json
                ],
            )?;

            for (idx, call_id) in call_ids.iter().enumerate() {
                if let Some(cid) = call_id {
                    tx.execute(
                        "INSERT INTO tool_calls (call_id, event_seq, effect_idx) VALUES (?1, ?2, ?3)",
                        params![cid, last_seq, idx],
                    )?;
                }
            }

            if !redacted.as_str().is_empty() {
                tx.execute(
                    "INSERT INTO events_fts(rowid, content) VALUES (?1, ?2)",
                    params![last_seq, redacted.as_str()],
                )?;
                if char_len >= 3 {
                    tx.execute(
                        "INSERT INTO events_trigram(rowid, content) VALUES (?1, ?2)",
                        params![last_seq, redacted.as_str()],
                    )?;
                }
            }
        }

        let pre_offset_hash = hash_prefix_before_offset(transcript_path, byte_offset)?;
        let final_state = if saw_partial {
            IngestState::PartialLine
        } else if let Some(r) = reset_reason {
            r
        } else {
            IngestState::Synced
        };

        tx.execute(
            "INSERT OR REPLACE INTO ingest_meta
             (id, transcript_path, file_dev, file_ino, byte_offset, pre_offset_hash, last_seq, ingest_state, compaction_gen)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                transcript_path.to_string_lossy().to_string(),
                file_dev.cast_signed(),
                file_ino.cast_signed(),
                byte_offset,
                pre_offset_hash,
                last_seq,
                ingest_state_str(final_state),
                compaction_gen
            ],
        )?;
        // Before the archive commits: if this fails, the archive must stay as it was, or the meter would
        // measure a rebuilt one against the old one's turns and stay silent.
        self.register_archive(key, transcript_path, is_new || reset_reason.is_some(), clock)?;
        if is_new {
            // Not on every ingest, because an older ctxctl that still runs makes its archive again.
            self.remove_older_archives(key)?;
        }
        tx.commit()?;

        Ok(IngestOutcome {
            state: final_state,
            indexed_through: (last_seq > 0).then_some(EventSeq(last_seq)),
            new_events,
        })
    }
}

/// What the rows so far say about the model and its replies, to tell what a new row changes.
struct LatestFacts {
    model: Option<String>,
    context_window: Option<u64>,
    /// With the model it came from.
    reply: Option<(Option<String>, ReplyUsage)>,
}

impl LatestFacts {
    fn load(tx: &Transaction<'_>) -> Result<Self, StoreError> {
        let (model, context_window) = tx
            .query_row(
                "SELECT model, context_window FROM model_changes ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let reply: Option<(Option<String>, String, String)> = tx
            .query_row(
                "SELECT model, reply_id, usage_json FROM replies ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let reply = match reply {
            Some((model, reply_id, usage)) => {
                let usage: UsageSnapshot = serde_json::from_str(&usage)?;
                Some((model, ReplyUsage { reply_id, usage }))
            }
            None => None,
        };
        Ok(Self {
            model,
            context_window,
            reply,
        })
    }

    /// Stores what differs from the row before. Most rows of a reply only repeat its usage.
    fn record(&mut self, tx: &Transaction<'_>, seq: u64, facts: Facts) -> Result<(), StoreError> {
        let model = facts.model.or_else(|| self.model.clone());
        let context_window = facts.context_window.or(self.context_window);
        if (&model, context_window) != (&self.model, self.context_window) {
            tx.execute(
                "INSERT INTO model_changes (seq, model, context_window) VALUES (?1, ?2, ?3)",
                params![seq, model, context_window],
            )?;
            (self.model, self.context_window) = (model, context_window);
        }
        let reply = facts.usage.map(|reply| (self.model.clone(), reply));
        if let Some((model, usage)) = &reply
            && reply != self.reply
        {
            tx.execute(
                "INSERT INTO replies (seq, reply_id, model, usage_json) VALUES (?1, ?2, ?3, ?4)",
                params![seq, usage.reply_id, model, serde_json::to_string(&usage.usage)?],
            )?;
            self.reply = reply;
        }
        Ok(())
    }
}

/// Confirms every effect of a call. A call ID that turns up again means its latest event.
fn confirm_tool_call(tx: &Transaction<'_>, call_id: &str, seq: u64) -> Result<(), StoreError> {
    tx.prepare_cached(
        "UPDATE tool_calls SET confirmed_seq = ?2 WHERE call_id = ?1 AND confirmed_seq IS NULL
         AND event_seq = (SELECT MAX(event_seq) FROM tool_calls WHERE call_id = ?1)",
    )?
    .execute(params![call_id, seq])?;
    Ok(())
}

fn payload_kind_str(p: &EventPayload) -> &'static str {
    match p {
        EventPayload::Text => "text",
        EventPayload::Image { .. } => "image",
        EventPayload::Truncated { .. } => "truncated",
    }
}

fn ingest_state_str(state: IngestState) -> &'static str {
    match state {
        IngestState::Synced => "synced",
        IngestState::PartialLine => "partial_line",
        IngestState::RotatedOrTruncated => "rotated_or_truncated",
        IngestState::Forked => "forked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use ctxctl_domain::{EffectStatus, Harness, REDACTOR_VERSION, SearchMode};
    use ctxctl_transcript::parser_version;
    use rusqlite::Connection;
    use serde_json::json;
    use tempfile::TempDir;

    use crate::SCHEMA_VERSION;
    use crate::session_archive::session_prefix;
    use crate::testing::{FixedClock, ingested, live, prompt_row, query, search};

    /// Opens a session's archive as another program would.
    fn open_behind_the_store(store: &ArchiveStore, key: &SessionKey) -> Connection {
        #[expect(clippy::disallowed_methods, reason = "it changes an archive behind the store's back")]
        let conn = Connection::open(store.archive_path(key));
        conn.unwrap()
    }

    #[test]
    fn the_archive_keeps_no_copy_of_what_was_said() {
        let said = "seven purple walruses juggle quietly";
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row(said));
        assert_eq!(search(&store, &key, &query("walruses", SearchMode::Fts)).len(), 1);

        let files = [&tmp.path().join("session"), &store.sessions_dir].map(|dir| fs::read_dir(dir).unwrap());
        for file in files.into_iter().flatten().map(|entry| entry.unwrap().path()) {
            if file.is_file() {
                let text = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
                assert!(!text.contains(said), "{}", file.display());
            }
        }
    }

    #[test]
    fn tools_claude_runs_from_its_repl_reach_the_trail_but_not_the_meter() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("repl.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/transcripts/claude_repl.jsonl"),
        )
        .unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "sess-repl".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        assert_eq!(
            live(&store, &key).artifact_trail().unwrap().entries,
            [ToolEffect::Edit {
                path: "/repo/src/client.rs".into(),
                status: EffectStatus::Confirmed
            }]
        );
        let meter = live(&store, &key).recorded_usage().unwrap();
        assert_eq!(
            meter.model.as_ref().map(|model| model.as_str()),
            Some("claude-opus-5-6")
        );
        assert_eq!(meter.usage.turns, 1);
        assert_eq!(meter.usage.last().unwrap().context_tokens, 42_000);
        assert_eq!(meter.usage.cumulative().output_tokens, 90);
    }

    #[test]
    fn an_archive_made_by_older_code_is_replaced() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("rollout.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/transcripts/codex_script_tools.jsonl"),
        )
        .unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Codex { thread_id: "t1".into() };
        let first = store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        assert_eq!(
            store
                .ingest_session(&key, &transcript, &FixedClock(101))
                .unwrap()
                .new_events,
            0
        );

        let (schema, parser, redactor) = (SCHEMA_VERSION, parser_version(Harness::Codex), REDACTOR_VERSION);
        // `xtask compare` reads the versions from the name too.
        let name = format!("{}-{schema}.{parser}.{redactor}.db", session_prefix("codex:t1"));
        assert_eq!(store.archive_path(&key), store.sessions_dir.join(name));
        for older in [
            String::new(),
            format!("-{}.{parser}.{redactor}", schema - 1),
            format!("-{schema}.{}.{redactor}", parser - 1),
            format!("-{schema}.{parser}.{}", redactor - 1),
        ] {
            assert!(store.claim_meter_turn(&key, 500).unwrap());
            let older = store
                .sessions_dir
                .join(format!("{}{older}.db", session_prefix("codex:t1")));
            fs::rename(store.archive_path(&key), &older).unwrap();

            let rebuilt = store.ingest_session(&key, &transcript, &FixedClock(102)).unwrap();
            assert_eq!(rebuilt.new_events, first.new_events);
            assert_eq!(live(&store, &key).artifact_trail().unwrap().entries.len(), 4);
            assert!(!older.exists(), "{}", older.display());
            assert!(
                store.claim_meter_turn(&key, 1).unwrap(),
                "the meter stays silent after a rebuild"
            );
        }
    }

    #[test]
    fn two_versions_of_ctxctl_keep_an_archive_each() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("one"));
        let transcript = store.get_session(&key).unwrap().unwrap().transcript_path;
        let ours = store.archive_path(&key);
        let prefix = session_prefix(&key.canonical_id());
        let theirs = [
            format!("{prefix}.db"),
            format!("{prefix}-{}.1.1.db", SCHEMA_VERSION + 1),
            // A later ctxctl may name its files in another way.
            format!("{prefix}-later.db"),
        ]
        .map(|name| store.sessions_dir.join(name));
        for file in &theirs {
            fs::write(file, "theirs").unwrap();
        }

        let mut growing = OpenOptions::new().append(true).open(&transcript).unwrap();
        growing.write_all(prompt_row("two").as_bytes()).unwrap();
        let outcome = store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        assert_eq!(outcome.new_events, 1, "it was indexed from the start");
        for file in &theirs {
            assert_eq!(fs::read(file).unwrap(), b"theirs", "{}", file.display());
        }

        // An older ctxctl that indexes a session again must not make the newer one do so too.
        fs::remove_file(&ours).unwrap();
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        assert_eq!(theirs.map(|file| file.exists()), [false, true, true]);

        assert!(store.purge_session(&key.canonical_id()).unwrap());
        assert_eq!(fs::read_dir(&store.sessions_dir).unwrap().count(), 0);
    }

    #[test]
    fn ingest_state_detects_partial_line_truncation_and_fork() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("agy.jsonl");
        let line1 =
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"first prompt\"}\n";
        let partial = "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"content\":\"half written";
        fs::write(&transcript, format!("{line1}{partial}")).unwrap();

        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Agy {
            conversation_id: "conv-1".into(),
        };
        let clock = FixedClock(100);

        let out1 = store.ingest_session(&key, &transcript, &clock).unwrap();
        assert_eq!(out1.state, IngestState::PartialLine);
        assert_eq!(out1.indexed_through, Some(EventSeq(1)));

        // Finish writing the partial line -> Synced.
        let mut fh = OpenOptions::new().append(true).open(&transcript).unwrap();
        fh.write_all(b" line\"}\n").unwrap();
        let out2 = store.ingest_session(&key, &transcript, &clock).unwrap();
        assert_eq!(out2.state, IngestState::Synced);
        assert_eq!(out2.indexed_through, Some(EventSeq(2)));

        // Rewrite earlier bytes with same length -> Forked.
        let rewritten = format!(
            "{}{}",
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"OTHER prompt\"}\n",
            "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"content\":\"half written line\"}\n"
        );
        fs::write(&transcript, rewritten).unwrap();
        let out3 = store.ingest_session(&key, &transcript, &clock).unwrap();
        assert_eq!(out3.state, IngestState::Forked);
        assert_eq!(out3.indexed_through, Some(EventSeq(2)));

        // Truncate -> RotatedOrTruncated.
        fs::write(&transcript, line1).unwrap();
        let out4 = store.ingest_session(&key, &transcript, &clock).unwrap();
        assert_eq!(out4.state, IngestState::RotatedOrTruncated);
        assert_eq!(out4.indexed_through, Some(EventSeq(1)));
    }

    #[test]
    fn overlapping_ingests_index_every_row_once() {
        const ROWS: usize = 100;
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", "");
        let transcript = store.get_session(&key).unwrap().unwrap().transcript_path;
        let done = AtomicBool::new(false);

        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        let outcome = store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
                        assert!(
                            matches!(outcome.state, IngestState::Synced | IngestState::PartialLine),
                            "{outcome:?}"
                        );
                    }
                });
            }
            let mut growing = OpenOptions::new().append(true).open(&transcript).unwrap();
            for row in 0..ROWS {
                growing.write_all(prompt_row(&format!("row {row}")).as_bytes()).unwrap();
                thread::sleep(Duration::from_millis(5));
            }
            done.store(true, Ordering::Relaxed);
        });

        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        let events = live(&store, &key).load_redacted_events().unwrap();
        let texts: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
        let expected: Vec<String> = (0..ROWS).map(|row| format!("row {row}")).collect();
        assert_eq!(texts, expected);
    }

    #[test]
    fn a_rebuild_that_fails_keeps_the_old_archive_and_runs_again() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        let transcript = store.get_session(&key).unwrap().unwrap().transcript_path;
        fs::write(&transcript, prompt_row("HELLO")).unwrap();

        // A directory opens like a file and fails when it is read, after the old archive is dropped.
        store.ingest_session(&key, tmp.path(), &FixedClock(100)).unwrap_err();
        assert_eq!(
            live(&store, &key).event_counts().unwrap().total,
            1,
            "the old archive is gone"
        );

        let rebuilt = store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        assert_eq!(rebuilt.state, IngestState::Forked);
        assert_eq!(rebuilt.new_events, 1);
    }

    #[test]
    fn a_rebuilt_archive_keeps_nothing_of_the_old_one_on_disk() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("agy.jsonl");
        let row = |step: u32, path: &str| {
            format!(
                "{{\"step_index\":{step},\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[{{\"name\":\"read_file\",\"args\":{{\"Path\":\"{path}\"}}}}]}}\n"
            )
        };
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Agy {
            conversation_id: "conv-1".into(),
        };
        let archive_mentions = |path: &str| {
            let db = store.archive_path(&key);
            let wal = PathBuf::from(format!("{}-wal", db.display()));
            [db, wal].iter().any(|file| {
                let bytes = if file.exists() {
                    fs::read(file).unwrap()
                } else {
                    Vec::new()
                };
                String::from_utf8_lossy(&bytes).contains(path)
            })
        };

        let before: String = (0..500).map(|step| row(step, "/old/path")).collect();
        fs::write(&transcript, before).unwrap();
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        assert!(archive_mentions("/old/path"));

        // Leave text in free pages too, as SQLite does when it merges index segments.
        open_behind_the_store(&store, &key)
            .execute_batch(
                "CREATE TABLE merged AS SELECT replace(effect_json, '/old/path', '/freed/path') AS text FROM events;
                 DROP TABLE merged;",
            )
            .unwrap();
        assert!(archive_mentions("/freed/path"));

        fs::write(&transcript, row(0, "/new/path")).unwrap();
        let rebuilt = store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        assert_eq!(rebuilt.state, IngestState::RotatedOrTruncated);
        assert!(archive_mentions("/new/path"));
        assert!(!archive_mentions("/old/path"));
        assert!(!archive_mentions("/freed/path"));
    }

    #[test]
    fn a_long_transcript_is_read_again_when_its_earlier_rows_change() {
        let session = |middle: &str, last: &str| -> String {
            [&"first".repeat(200), middle, &last.repeat(200)]
                .map(prompt_row)
                .concat()
        };
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &session("draft one", "last"));
        let transcript = store.get_session(&key).unwrap().unwrap().transcript_path;
        let ingest = || store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        fs::write(&transcript, session("draft one", "best")).unwrap();
        assert_eq!(ingest().state, IngestState::Forked);

        let replacement = tmp.path().join("replacement.jsonl");
        fs::write(&replacement, session("draft two", "best")).unwrap();
        fs::rename(&replacement, &transcript).unwrap();
        assert_eq!(ingest().state, IngestState::RotatedOrTruncated);
    }

    #[test]
    fn a_row_without_text_is_an_event_only_when_it_has_other_content() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let ingest = |key: &SessionKey, row: serde_json::Value| {
            let transcript = tmp.path().join("session.jsonl");
            fs::write(&transcript, format!("{row}\n")).unwrap();
            store.ingest_session(key, &transcript, &FixedClock(100)).unwrap()
        };

        let codex = SessionKey::Codex { thread_id: "t1".into() };
        let count = json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
            "total_token_usage": {"input_tokens": 9}, "last_token_usage": {"input_tokens": 9}}}});
        assert_eq!(ingest(&codex, count).indexed_through, None);
        assert_eq!(live(&store, &codex).recorded_usage().unwrap().usage.turns, 1);

        let claude = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        let image = json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "image", "source": {"media_type": "image/png"}}]}});
        assert_eq!(ingest(&claude, image).indexed_through, Some(EventSeq(1)));
    }

    #[test]
    fn a_result_settles_every_effect_of_its_call() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        let rows = [("t1", "a", false), ("t2", "b", true)].map(|(id, name, is_error)| {
            let command = format!("cd /repo && echo x > {name}1.rs && echo x > {name}2.rs");
            format!(
                "{}\n{}\n",
                json!({"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]}}),
                json!({"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": id, "content": "", "is_error": is_error}]}}),
            )
        });
        fs::write(&transcript, rows.concat()).unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "s-shell".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        use EffectStatus::{Attempted, Confirmed};
        let exec = |summary: &str, status| ToolEffect::Exec {
            summary: summary.into(),
            status,
        };
        let edit = |path: &str, status| ToolEffect::Edit {
            path: path.into(),
            status,
        };
        let trail = live(&store, &key).artifact_trail().unwrap();
        assert_eq!(
            trail.entries,
            [
                exec("cd /repo && echo x > a1.rs && echo x > a2.rs", Confirmed),
                edit("/repo/a1.rs", Confirmed),
                edit("/repo/a2.rs", Confirmed),
                exec("cd /repo && echo x > b1.rs && echo x > b2.rs", Attempted),
                edit("/repo/b1.rs", Attempted),
                edit("/repo/b2.rs", Attempted),
            ]
        );
    }
}
