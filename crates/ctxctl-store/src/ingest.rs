//! Indexes a transcript's new rows into its session's archive.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

use ctxctl_domain::{Clock, EventSeq, Redactor, ReplyUsage, SessionKey, ToolEffect, UsageSnapshot, estimate_tokens};
use ctxctl_transcript::{EventPayload, Facts, ParseOutcome, ToolOutcome, parse_line};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::connection::{begin_write, open_conn};
use crate::session_archive::{init_session_db, load_ingest_meta, reset_session_db};
use crate::source::{file_identity, hash_prefix_before_offset};
use crate::{ArchiveStore, StoreError};

/// How many types of unrecognized row an archive lists. With the length of each, it bounds what a
/// transcript can add to an answer.
const MAX_UNRECOGNIZED_KINDS: usize = 16;
const MAX_KIND_CHARS: usize = 64;

/// How much of a transcript one transaction indexes, which takes well under a second. A harness stops a
/// hook after a few seconds, and what is committed by then is what the next hook doesn't have to do again.
const CHUNK_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct IngestOutcome {
    pub rebuilt: Option<RebuildReason>,
    /// The harness was still writing the last row, which the next ingest reads.
    pub tail_incomplete: bool,
    pub indexed_through: Option<EventSeq>,
    pub new_events: usize,
}

struct Chunk {
    outcome: IngestOutcome,
    reached_the_end: bool,
}

/// Why the session was indexed again from the start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildReason {
    /// Its archive was made by an older ctxctl.
    OlderArchive,
    /// The transcript is another file, or shorter than what was indexed.
    TranscriptReplaced,
    /// The transcript's indexed rows changed.
    TranscriptRewritten,
}

/// Why a row left nothing in the archive but a count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SkipReason {
    Unrecognized,
    /// Of a type that came after the archive had as many as it lists.
    OtherUnrecognized,
    Invalid,
}

impl SkipReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unrecognized => "unrecognized",
            Self::OtherUnrecognized => "other_unrecognized",
            Self::Invalid => "invalid",
        }
    }
}

impl ArchiveStore {
    /// Incrementally ingest new complete JSONL lines from `transcript_path` into the session's archive.
    pub fn ingest_session(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
    ) -> Result<IngestOutcome, StoreError> {
        self.ingest_in_chunks(key, transcript_path, clock, CHUNK_BYTES)
    }

    fn ingest_in_chunks(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
        chunk_bytes: u64,
    ) -> Result<IngestOutcome, StoreError> {
        if !transcript_path.exists() {
            return Err(StoreError::TranscriptNotFound(key.canonical_id()));
        }

        let mut conn = open_conn(&self.archive_path(key))?;
        let mut rebuilt = None;
        let mut new_events = 0usize;
        loop {
            let chunk = self.ingest_chunk(&mut conn, key, transcript_path, clock, chunk_bytes)?;
            rebuilt = rebuilt.or(chunk.outcome.rebuilt);
            new_events = new_events.saturating_add(chunk.outcome.new_events);
            if chunk.reached_the_end {
                return Ok(IngestOutcome {
                    rebuilt,
                    new_events,
                    ..chunk.outcome
                });
            }
        }
    }

    /// Indexes the next rows, up to the one that reaches `chunk_bytes`, and commits them with the place
    /// where they end.
    fn ingest_chunk(
        &self,
        conn: &mut Connection,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
        chunk_bytes: u64,
    ) -> Result<Chunk, StoreError> {
        // Lock before reading the checkpoint or the transcript's length: an ingest that waits here
        // must continue from what the one before it wrote.
        let tx = begin_write(conn)?;
        init_session_db(&tx)?;

        let mut file = File::open(transcript_path)?;
        let meta = file.metadata()?;
        let file_len = meta.len();
        let (file_dev, file_ino) = file_identity(&meta);

        let mut rebuilt = None;
        let existing = load_ingest_meta(&tx)?;
        let is_new = existing.is_none();

        let (mut byte_offset, mut last_seq) = if let Some(m) = existing {
            if m.transcript_path != transcript_path.to_string_lossy()
                || m.file_dev != file_dev
                || m.file_ino != file_ino
                || file_len < m.byte_offset
            {
                rebuilt = Some(RebuildReason::TranscriptReplaced);
                (0u64, 0u64)
            } else {
                let current_hash = hash_prefix_before_offset(transcript_path, m.byte_offset)?;
                if current_hash != m.pre_offset_hash {
                    rebuilt = Some(RebuildReason::TranscriptRewritten);
                    (0u64, 0u64)
                } else {
                    (m.byte_offset, m.last_seq)
                }
            }
        } else {
            (0u64, 0u64)
        };

        if rebuilt.is_some() {
            reset_session_db(&tx)?;
        }
        let mut latest = LatestFacts::load(&tx)?;
        let mut listed_kinds = ListedKinds::load(&tx)?;

        file.seek(SeekFrom::Start(byte_offset))?;
        let mut rows = BufReader::new(file);
        let mut line = Vec::new();
        let chunk_end = byte_offset.saturating_add(chunk_bytes);

        let mut new_events = 0usize;
        let mut reached_the_end = false;
        let mut tail_incomplete = false;
        let redactor = Redactor;

        while byte_offset < chunk_end {
            line.clear();
            if rows.read_until(b'\n', &mut line)? == 0 {
                reached_the_end = true;
                break;
            }
            let Some(line_bytes) = line.strip_suffix(b"\n") else {
                // Trailing bytes without newline: leave byte_offset before this incomplete line.
                reached_the_end = true;
                tail_incomplete = true;
                break;
            };
            let line_start = byte_offset;
            byte_offset = byte_offset.saturating_add(line.len() as u64);

            let Ok(line_str) = std::str::from_utf8(line_bytes) else {
                count_skipped(&tx, last_seq, SkipReason::Invalid, "")?;
                continue;
            };
            let (event, facts) = match parse_line(key.harness(), line_str) {
                Ok(ParseOutcome::Event(event, facts)) => (Some(event), facts),
                Ok(ParseOutcome::Facts(facts)) => (None, facts),
                Ok(ParseOutcome::Bookkeeping) => continue,
                Ok(ParseOutcome::Unrecognized { kind }) => {
                    let kind = redactor.redact_name(&kind).shortened(MAX_KIND_CHARS);
                    if listed_kinds.list(kind.as_str()) {
                        count_skipped(&tx, last_seq, SkipReason::Unrecognized, kind.as_str())?;
                    } else {
                        count_skipped(&tx, last_seq, SkipReason::OtherUnrecognized, "")?;
                    }
                    continue;
                }
                Err(_) => {
                    count_skipped(&tx, last_seq, SkipReason::Invalid, "")?;
                    continue;
                }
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
        tx.execute(
            "INSERT OR REPLACE INTO ingest_meta
             (id, transcript_path, file_dev, file_ino, byte_offset, pre_offset_hash, last_seq)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                transcript_path.to_string_lossy().to_string(),
                file_dev.cast_signed(),
                file_ino.cast_signed(),
                byte_offset,
                pre_offset_hash,
                last_seq
            ],
        )?;
        // Before the archive commits: if this fails, the archive must stay as it was, or the meter would
        // measure a rebuilt one against the old one's turns and stay silent.
        self.register_archive(key, transcript_path, is_new || rebuilt.is_some(), clock)?;
        // Not on every ingest, because an older ctxctl that still runs makes its archive again.
        if is_new && self.remove_older_archives(key)? {
            rebuilt = Some(RebuildReason::OlderArchive);
        }
        tx.commit()?;

        Ok(Chunk {
            outcome: IngestOutcome {
                rebuilt,
                tail_incomplete,
                indexed_through: (last_seq > 0).then_some(EventSeq(last_seq)),
                new_events,
            },
            reached_the_end,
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
            tx.prepare_cached("INSERT INTO model_changes (seq, model, context_window) VALUES (?1, ?2, ?3)")?
                .execute(params![seq, model, context_window])?;
            (self.model, self.context_window) = (model, context_window);
        }
        let reply = facts.usage.map(|reply| (self.model.clone(), reply));
        if let Some((model, usage)) = &reply
            && reply != self.reply
        {
            tx.prepare_cached("INSERT INTO replies (seq, reply_id, model, usage_json) VALUES (?1, ?2, ?3, ?4)")?
                .execute(params![
                    seq,
                    usage.reply_id,
                    model,
                    serde_json::to_string(&usage.usage)?
                ])?;
            self.reply = reply;
        }
        Ok(())
    }
}

/// The types of unrecognized row that the archive lists: the first ones to come, so a session read as it
/// grows lists the same ones as one read at the end.
struct ListedKinds(BTreeSet<String>);

impl ListedKinds {
    fn load(tx: &Transaction<'_>) -> Result<Self, StoreError> {
        let kinds = tx
            .prepare("SELECT DISTINCT kind FROM skipped_rows WHERE reason = ?1")?
            .query_map(params![SkipReason::Unrecognized.as_str()], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(Self(kinds))
    }

    /// Whether the archive lists this type, which it does from now on if there is room.
    fn list(&mut self, kind: &str) -> bool {
        if !self.0.contains(kind) && self.0.len() < MAX_UNRECOGNIZED_KINDS {
            self.0.insert(kind.into());
        }
        self.0.contains(kind)
    }
}

fn count_skipped(tx: &Transaction<'_>, seq: u64, reason: SkipReason, kind: &str) -> Result<(), StoreError> {
    tx.prepare_cached(
        "INSERT INTO skipped_rows (reason, kind, seq, row_count) VALUES (?1, ?2, ?3, 1)
         ON CONFLICT DO UPDATE SET row_count = row_count + 1",
    )?
    .execute(params![reason.as_str(), kind, seq])?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    use ctxctl_domain::{EffectStatus, Harness, REDACTED_MARKER, REDACTOR_VERSION, ReadCutoff, SearchMode};
    use ctxctl_transcript::parser_version;
    use serde_json::json;
    use tempfile::TempDir;

    use crate::SCHEMA_VERSION;
    use crate::session_archive::session_prefix;
    use crate::testing::{FixedClock, agy_row, ingested, live, prompt_row, query, search};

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
        assert_eq!(first.rebuilt, None);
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
            assert_eq!(rebuilt.rebuilt, Some(RebuildReason::OlderArchive));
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
    fn an_ingest_says_why_it_started_again_and_whether_the_last_row_is_whole() {
        use RebuildReason::{TranscriptReplaced, TranscriptRewritten};

        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", "");
        let transcript = store.get_session(&key).unwrap().unwrap().transcript_path;
        let (first, second) = (prompt_row("first"), prompt_row("second"));
        let (half, rest) = second.split_at(20);
        let other = prompt_row("other");
        for (rows, rebuilt, tail_incomplete, indexed) in [
            (format!("{first}{half}"), None, true, 1),
            (format!("{first}{half}{rest}"), None, false, 2),
            (format!("{other}{second}"), Some(TranscriptRewritten), false, 2),
            (format!("{first}{second}{half}"), Some(TranscriptRewritten), true, 2),
            (first.clone(), Some(TranscriptReplaced), false, 1),
            (half.into(), Some(TranscriptReplaced), true, 0),
        ] {
            fs::write(&transcript, &rows).unwrap();
            let outcome = store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
            assert_eq!(
                (outcome.rebuilt, outcome.tail_incomplete, outcome.indexed_through),
                (rebuilt, tail_incomplete, (indexed > 0).then_some(EventSeq(indexed))),
                "{rows}"
            );
        }
    }

    #[test]
    fn rows_that_leave_nothing_in_the_archive_are_counted_once() {
        let kind = |n: usize| agy_row(json!({"type": format!("NEW_{n}")}));
        let invalid = [&b"[1]\n"[..], b"{\n", b"\xff\n"].concat();
        let known: Vec<u8> = [prompt_row("hello"), "\n".into()].concat().into_bytes();
        let unrecognized: Vec<u8> = (0..MAX_UNRECOGNIZED_KINDS + 3)
            .map(kind)
            .collect::<String>()
            .into_bytes();
        let again = [kind(0), kind(MAX_UNRECOGNIZED_KINDS)].concat().into_bytes();
        let parts = [known, unrecognized, again, invalid];

        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", "");
        let transcript = store.get_session(&key).unwrap().unwrap().transcript_path;
        let mut growing = OpenOptions::new().append(true).open(&transcript).unwrap();
        for part in &parts {
            growing.write_all(part).unwrap();
            store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        }
        let grown = live(&store, &key).skipped_rows().unwrap();
        let rows = |kind: &str| {
            let of_kind = grown.unrecognized.iter().find(|rows| rows.kind.as_str() == kind);
            of_kind.map(|rows| rows.rows)
        };
        assert_eq!(grown.unrecognized.len(), MAX_UNRECOGNIZED_KINDS);
        assert_eq!((rows("NEW_0"), rows("NEW_1")), (Some(2), Some(1)));
        assert_eq!((grown.other_unrecognized, grown.invalid), (4, 3));

        // Each part again in a file of its own, which rebuilds the archive.
        let copy = tmp.path().join("copy.jsonl");
        fs::write(&copy, parts.concat()).unwrap();
        let outcome = store.ingest_session(&key, &copy, &FixedClock(100)).unwrap();
        assert_eq!(outcome.rebuilt, Some(RebuildReason::TranscriptReplaced));
        assert_eq!(live(&store, &key).skipped_rows().unwrap(), grown);
    }

    #[test]
    fn a_type_of_row_is_redacted_and_cut_before_it_is_stored() {
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        let long = "x".repeat(500);
        let rows = [secret.as_str(), &long].map(|kind| agy_row(json!({ "type": kind })));
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &rows.concat());
        let skipped = live(&store, &key).skipped_rows().unwrap();
        let kinds: Vec<&str> = skipped.unrecognized.iter().map(|rows| rows.kind.as_str()).collect();
        assert_eq!(kinds, [REDACTED_MARKER, &format!("{}…", "x".repeat(MAX_KIND_CHARS))]);

        let stored: String = open_behind_the_store(&store, &key)
            .query_row("SELECT group_concat(kind) FROM skipped_rows", [], |r| r.get(0))
            .unwrap();
        assert!(!stored.contains(&secret) && !stored.contains(&long), "{stored}");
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
                        assert_eq!(outcome.rebuilt, None);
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
    fn an_ingest_that_was_stopped_goes_on_where_its_last_chunk_ended() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("claude.jsonl");
        let rows = include_str!("../../../tests/fixtures/transcripts/claude_every_row.jsonl");
        fs::write(&transcript, rows).unwrap();
        let key = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        let store = |name: &str| ArchiveStore::open(tmp.path().join(name)).unwrap();
        let contents = |store: &ArchiveStore| {
            let archive = live(store, &key);
            format!(
                "{:?} {:?} {:?} {:?}",
                archive.load_redacted_events().unwrap(),
                archive.artifact_trail().unwrap(),
                archive.recorded_usage().unwrap(),
                archive.skipped_rows().unwrap(),
            )
        };

        let whole = store("whole");
        let at_once = whole.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        let stopped = store("stopped");
        let mut conn = open_conn(&stopped.archive_path(&key)).unwrap();
        let half = rows.len() as u64 / 2;
        let chunk = stopped.ingest_chunk(&mut conn, &key, &transcript, &FixedClock(100), half);
        let chunk = chunk.unwrap();
        assert!(!chunk.reached_the_end);
        assert!(chunk.outcome.new_events > 0);
        let rest = stopped
            .ingest_in_chunks(&key, &transcript, &FixedClock(100), 1)
            .unwrap();
        assert_eq!(rest.rebuilt, None);
        assert_eq!(chunk.outcome.new_events + rest.new_events, at_once.new_events);
        assert_eq!(rest.indexed_through, at_once.indexed_through);
        assert_eq!(contents(&stopped), contents(&whole));
    }

    #[test]
    fn an_archive_whose_first_rows_are_still_being_indexed_is_not_there_yet() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        fs::remove_file(store.archive_path(&key)).unwrap();
        let mut conn = open_conn(&store.archive_path(&key)).unwrap();
        let tx = begin_write(&mut conn).unwrap();
        init_session_db(&tx).unwrap();
        assert!(store.archive_at(&key, ReadCutoff::Live).unwrap().is_none());
        tx.commit().unwrap();
        assert!(store.archive_at(&key, ReadCutoff::Live).unwrap().is_some());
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
        assert_eq!(rebuilt.rebuilt, Some(RebuildReason::TranscriptRewritten));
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
        assert_eq!(rebuilt.rebuilt, Some(RebuildReason::TranscriptReplaced));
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
        assert_eq!(ingest().rebuilt, Some(RebuildReason::TranscriptRewritten));

        let replacement = tmp.path().join("replacement.jsonl");
        fs::write(&replacement, session("draft two", "best")).unwrap();
        fs::rename(&replacement, &transcript).unwrap();
        assert_eq!(ingest().rebuilt, Some(RebuildReason::TranscriptReplaced));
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
