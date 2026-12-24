//! SQLite archive storage (`registry.db` + per-session `sessions/<key>.db`),
//! single redacted `SourceReader` path, and contentless word + trigram FTS5 indexes.

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use ctxctl_domain::{
    ArtifactTrail, Clock, CompactionGeneration, EffectStatus, EventPayload, EventSeq, Harness, HumanQuote, IngestState,
    InspectDetail, InspectEventItem, InspectReport, ModelCatalog, PolicyLimits, Provenance, REDACTOR_VERSION,
    ReadCursor, ReadCutoff, ReadError, ReadPage, RedactedText, Redactor, SearchHit, SearchMode, SearchQuery,
    SessionKey, SessionUsage, ToolEffect, WorkspaceSnapshot, estimate_tokens,
};
use ctxctl_transcript::{parse_line, parser_version};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params};
use thiserror::Error;

/// How long a connection waits for a lock that another process holds.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("read error: {0}")]
    Read(#[from] ReadError),
}

#[derive(Clone, Debug)]
pub struct SessionRecord {
    pub canonical_id: String,
    pub session_key: SessionKey,
    pub harness: Harness,
    pub db_file: String,
    pub transcript_path: PathBuf,
    pub started_at: u64,
    pub last_seen_at: u64,
    pub last_meter_turn: u32,
}

#[derive(Clone, Debug)]
pub struct CallBinding {
    pub tool_use_id: String,
    pub session_key: SessionKey,
    pub transcript_path: PathBuf,
    pub created_at: u64,
}

#[derive(Clone, Debug)]
pub struct StoredRedactedEvent {
    pub seq: EventSeq,
    pub provenance: Provenance,
    pub tool_name: Option<String>,
    pub text: RedactedText,
    pub is_compaction_boundary: bool,
}

#[derive(Clone, Debug)]
pub struct IngestOutcome {
    pub state: IngestState,
    pub indexed_through: Option<EventSeq>,
    pub new_events: usize,
}

/// Manages `registry.db` and per-session `sessions/<hash>.db` archives under `state_dir`.
pub struct ArchiveStore {
    state_dir: PathBuf,
    sessions_dir: PathBuf,
    registry_path: PathBuf,
}

impl ArchiveStore {
    pub fn open(state_dir: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let state_dir = state_dir.into();
        let sessions_dir = state_dir.join("sessions");
        ensure_dir_0700(&state_dir)?;
        ensure_dir_0700(&sessions_dir)?;
        let registry_path = state_dir.join("registry.db");
        let store = Self {
            state_dir,
            sessions_dir,
            registry_path,
        };
        store.init_registry()?;
        Ok(store)
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn open_conn(path: &Path) -> Result<Connection, StoreError> {
        if !path.exists() {
            let _ = OpenOptions::new().create(true).write(true).truncate(false).open(path)?;
        }
        set_file_0600(path)?;
        #[expect(clippy::disallowed_methods, reason = "this is `open_conn`")]
        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        switch_to_wal(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(conn)
    }

    fn init_registry(&self) -> Result<(), StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                canonical_id TEXT PRIMARY KEY,
                harness TEXT NOT NULL,
                session_key_json TEXT NOT NULL,
                db_file TEXT NOT NULL,
                transcript_path TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL,
                last_meter_turn INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS call_bindings (
                tool_use_id TEXT PRIMARY KEY,
                canonical_id TEXT NOT NULL,
                session_key_json TEXT NOT NULL,
                transcript_path TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workspace_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                canonical_id TEXT NOT NULL,
                captured_at INTEGER NOT NULL,
                snapshot_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_ws_session_time
                ON workspace_snapshots(canonical_id, captured_at DESC);",
        )?;
        Ok(())
    }

    fn session_db_name(canonical_id: &str) -> String {
        format!("{:016x}.db", fnv1a64(canonical_id.as_bytes()))
    }

    fn session_db_path(&self, db_file: &str) -> PathBuf {
        self.sessions_dir.join(db_file)
    }

    pub fn register_session(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
    ) -> Result<SessionRecord, StoreError> {
        let now = clock.now_unix_secs();
        let canonical_id = key.canonical_id();
        let db_file = Self::session_db_name(&canonical_id);
        let key_json = serde_json::to_string(key)?;
        let path_str = transcript_path.to_string_lossy().to_string();

        let conn = Self::open_conn(&self.registry_path)?;
        conn.execute(
            "INSERT INTO sessions (canonical_id, harness, session_key_json, db_file, transcript_path, started_at, last_seen_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(canonical_id) DO UPDATE SET
                transcript_path = excluded.transcript_path,
                last_seen_at = excluded.last_seen_at",
            params![canonical_id, key.harness().as_str(), key_json, db_file, path_str, now],
        )?;
        self.get_session(key)?
            .ok_or_else(|| StoreError::Read(ReadError::SourceUnavailable))
    }

    pub fn get_session(&self, key: &SessionKey) -> Result<Option<SessionRecord>, StoreError> {
        let canonical_id = key.canonical_id();
        let conn = Self::open_conn(&self.registry_path)?;
        let row = conn
            .query_row(
                "SELECT canonical_id, harness, session_key_json, db_file, transcript_path, started_at, last_seen_at, last_meter_turn
                 FROM sessions WHERE canonical_id = ?1",
                params![canonical_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, u64>(5)?,
                        r.get::<_, u64>(6)?,
                        r.get::<_, u32>(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((cid, _harness, key_json, db_file, tpath, started_at, last_seen_at, last_meter_turn)) = row else {
            return Ok(None);
        };
        let session_key: SessionKey = serde_json::from_str(&key_json)?;
        Ok(Some(SessionRecord {
            canonical_id: cid,
            harness: session_key.harness(),
            session_key,
            db_file,
            transcript_path: PathBuf::from(tpath),
            started_at,
            last_seen_at,
            last_meter_turn,
        }))
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        let mut stmt = conn.prepare(
            "SELECT canonical_id, session_key_json, db_file, transcript_path, started_at, last_seen_at, last_meter_turn
             FROM sessions ORDER BY last_seen_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, u64>(4)?,
                r.get::<_, u64>(5)?,
                r.get::<_, u32>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (cid, key_json, db_file, tpath, started_at, last_seen_at, last_meter_turn) = row?;
            let session_key: SessionKey = serde_json::from_str(&key_json)?;
            out.push(SessionRecord {
                canonical_id: cid,
                harness: session_key.harness(),
                session_key,
                db_file,
                transcript_path: PathBuf::from(tpath),
                started_at,
                last_seen_at,
                last_meter_turn,
            });
        }
        Ok(out)
    }

    pub fn record_call_binding(
        &self,
        tool_use_id: &str,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        self.register_session(key, transcript_path, clock)?;
        let conn = Self::open_conn(&self.registry_path)?;
        let key_json = serde_json::to_string(key)?;
        conn.execute(
            "INSERT OR REPLACE INTO call_bindings (tool_use_id, canonical_id, session_key_json, transcript_path, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                tool_use_id,
                key.canonical_id(),
                key_json,
                transcript_path.to_string_lossy().to_string(),
                clock.now_unix_secs()
            ],
        )?;
        Ok(())
    }

    pub fn lookup_call_binding(&self, tool_use_id: &str) -> Result<Option<CallBinding>, StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        let row = conn
            .query_row(
                "SELECT tool_use_id, session_key_json, transcript_path, created_at FROM call_bindings WHERE tool_use_id = ?1",
                params![tool_use_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, u64>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, key_json, tpath, created_at)) = row else {
            return Ok(None);
        };
        Ok(Some(CallBinding {
            tool_use_id: id,
            session_key: serde_json::from_str(&key_json)?,
            transcript_path: PathBuf::from(tpath),
            created_at,
        }))
    }

    pub fn record_workspace_snapshot(
        &self,
        key: &SessionKey,
        snapshot: &WorkspaceSnapshot,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        let json = serde_json::to_string(snapshot)?;
        conn.execute(
            "INSERT INTO workspace_snapshots (canonical_id, captured_at, snapshot_json) VALUES (?1, ?2, ?3)",
            params![key.canonical_id(), clock.now_unix_secs(), json],
        )?;
        Ok(())
    }

    pub fn latest_workspace_snapshot(
        &self,
        key: &SessionKey,
        before_unix_secs: Option<u64>,
    ) -> Result<Option<WorkspaceSnapshot>, StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        let json: Option<String> = match before_unix_secs {
            Some(ts) => conn
                .query_row(
                    "SELECT snapshot_json FROM workspace_snapshots
                     WHERE canonical_id = ?1 AND captured_at <= ?2
                     ORDER BY captured_at DESC, id DESC LIMIT 1",
                    params![key.canonical_id(), ts],
                    |r| r.get(0),
                )
                .optional()?,
            None => conn
                .query_row(
                    "SELECT snapshot_json FROM workspace_snapshots
                     WHERE canonical_id = ?1
                     ORDER BY captured_at DESC, id DESC LIMIT 1",
                    params![key.canonical_id()],
                    |r| r.get(0),
                )
                .optional()?,
        };
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    /// Atomically claim meter emission for `turn` so parallel hooks never emit duplicate meter lines.
    pub fn claim_meter_turn(&self, key: &SessionKey, turn: u32) -> Result<bool, StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        let changed = conn.execute(
            "UPDATE sessions SET last_meter_turn = ?2 WHERE canonical_id = ?1 AND last_meter_turn < ?2",
            params![key.canonical_id(), turn],
        )?;
        Ok(changed > 0)
    }

    /// A rebuilt archive counts its turns again from the start.
    fn reset_meter_turn(&self, key: &SessionKey) -> Result<(), StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        conn.execute(
            "UPDATE sessions SET last_meter_turn = 0 WHERE canonical_id = ?1",
            params![key.canonical_id()],
        )?;
        Ok(())
    }

    fn init_session_db(tx: &Transaction<'_>) -> Result<(), StoreError> {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS ingest_meta (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                transcript_path TEXT NOT NULL,
                file_dev INTEGER NOT NULL,
                file_ino INTEGER NOT NULL,
                byte_offset INTEGER NOT NULL,
                pre_offset_hash TEXT NOT NULL,
                last_seq INTEGER NOT NULL,
                redactor_version INTEGER NOT NULL,
                ingest_state TEXT NOT NULL,
                model TEXT,
                context_window INTEGER,
                usage_json TEXT NOT NULL,
                compaction_gen INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY,
                source_offset INTEGER NOT NULL,
                source_len INTEGER NOT NULL,
                provenance TEXT NOT NULL,
                tool_name TEXT,
                est_tokens INTEGER NOT NULL,
                redacted_char_len INTEGER NOT NULL,
                is_compaction_boundary INTEGER NOT NULL DEFAULT 0,
                payload_kind TEXT NOT NULL,
                effect_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS tool_calls (
                call_id TEXT NOT NULL,
                event_seq INTEGER NOT NULL,
                effect_idx INTEGER NOT NULL,
                PRIMARY KEY (call_id, event_seq, effect_idx)
            ) WITHOUT ROWID;
            CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(content, tokenize='unicode61', content='');
            CREATE VIRTUAL TABLE IF NOT EXISTS events_trigram USING fts5(content, tokenize='trigram', content='');",
        )?;
        Ok(())
    }

    /// Empty the archive and erase its text from the file. `VACUUM` would also erase it, but can't run
    /// in the transaction that rebuilds the archive.
    fn reset_session_db(tx: &Transaction<'_>) -> Result<(), StoreError> {
        tx.execute_batch(
            "PRAGMA secure_delete = ON;
             -- secure_delete zeroes only the pages freed from here on, so fill those already free.
             CREATE TABLE free_pages (filler BLOB);
             INSERT INTO free_pages
                SELECT zeroblob(freelist_count * page_size) FROM pragma_freelist_count, pragma_page_size;
             DROP TABLE free_pages;
             DROP TABLE IF EXISTS events_fts;
             DROP TABLE IF EXISTS events_trigram;
             DROP TABLE IF EXISTS tool_calls;
             DROP TABLE IF EXISTS events;
             DROP TABLE IF EXISTS ingest_meta;",
        )?;
        Self::init_session_db(tx)
    }

    /// Incrementally ingest new complete JSONL lines from `transcript_path` into `sessions/<key>.db`.
    pub fn ingest_session(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
    ) -> Result<IngestOutcome, StoreError> {
        let rec = self.register_session(key, transcript_path, clock)?;
        if !transcript_path.exists() {
            return Err(StoreError::Read(ReadError::SourceUnavailable));
        }

        let db_path = self.session_db_path(&rec.db_file);
        let mut conn = Self::open_conn(&db_path)?;
        // Lock before reading the checkpoint or the transcript's length: an ingest that waits here
        // must continue from what the one before it wrote.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::init_session_db(&tx)?;

        let mut file = File::open(transcript_path)?;
        let meta = file.metadata()?;
        let file_len = meta.len();
        let (file_dev, file_ino) = file_identity(&meta);

        let indexed_by: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let indexed: bool = tx.query_row("SELECT EXISTS (SELECT 1 FROM ingest_meta)", [], |r| r.get(0))?;
        let mut reset_reason: Option<IngestState> = None;
        // An older version's columns can differ too, so check before reading them.
        let existing = if indexed && indexed_by != parser_version(key.harness()) {
            reset_reason = Some(IngestState::RotatedOrTruncated);
            None
        } else {
            load_ingest_meta(&tx)?
        };

        let (mut byte_offset, mut last_seq, mut model, mut context_window, mut usage, mut compaction_gen) =
            if let Some(m) = existing {
                if m.redactor_version != REDACTOR_VERSION
                    || m.transcript_path != transcript_path.to_string_lossy()
                    || m.file_dev != file_dev
                    || m.file_ino != file_ino
                    || file_len < m.byte_offset
                {
                    reset_reason = Some(IngestState::RotatedOrTruncated);
                    (0u64, 0u64, None, None, SessionUsage::default(), 0u32)
                } else {
                    let current_hash = hash_prefix_before_offset(transcript_path, m.byte_offset)?;
                    if current_hash != m.pre_offset_hash {
                        reset_reason = Some(IngestState::Forked);
                        (0u64, 0u64, None, None, SessionUsage::default(), 0u32)
                    } else {
                        (
                            m.byte_offset,
                            m.last_seq,
                            m.model,
                            m.context_window,
                            m.usage,
                            m.compaction_gen,
                        )
                    }
                }
            } else {
                (0u64, 0u64, None, None, SessionUsage::default(), 0u32)
            };

        if reset_reason.is_some() {
            // First, so that a rebuild never commits with the old count, which would silence the meter.
            self.reset_meter_turn(key)?;
            Self::reset_session_db(&tx)?;
        }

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
            let Ok(Some(parsed)) = parse_line(key.harness(), line_str) else {
                continue;
            };

            if let Some(m) = parsed.model {
                model = Some(m);
            }
            if let Some(win) = parsed.context_window {
                context_window = Some(win);
            }
            if let Some(u) = parsed.usage {
                usage.record(u);
            }
            if parsed.is_compaction_boundary {
                compaction_gen = compaction_gen.saturating_add(1);
            }

            // Correlate tool_result confirmations back to prior Attempted ToolEffects.
            for conf in &parsed.confirmations {
                if !conf.is_error {
                    confirm_tool_call(&tx, &conf.call_id)?;
                }
            }

            let redacted = redactor.redact(&parsed.text_for_index);
            let char_len = redacted.char_len();
            let est_tokens = estimate_tokens(char_len);
            let (call_ids, effects): (Vec<Option<String>>, Vec<ToolEffect>) = parsed
                .tool_effects
                .into_iter()
                .map(|(call_id, effect)| (call_id, effect.redacted(redactor)))
                .unzip();
            let effect_json = serde_json::to_string(&effects)?;
            let payload_kind = payload_kind_str(&parsed.payload);

            // Skip empty metadata-only token_count rows from archive event list unless they carry text/effects/boundary.
            if char_len == 0 && effects.is_empty() && !parsed.is_compaction_boundary && payload_kind == "text" {
                continue;
            }

            last_seq = last_seq.saturating_add(1);
            new_events = new_events.saturating_add(1);
            tx.execute(
                "INSERT INTO events (seq, source_offset, source_len, provenance, tool_name, est_tokens, redacted_char_len, is_compaction_boundary, payload_kind, effect_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    last_seq,
                    line_start,
                    line_bytes.len(),
                    parsed.provenance.as_str(),
                    parsed.tool_name,
                    est_tokens,
                    char_len,
                    i64::from(parsed.is_compaction_boundary),
                    payload_kind,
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

        tx.pragma_update(None, "user_version", parser_version(key.harness()))?;
        tx.execute(
            "INSERT OR REPLACE INTO ingest_meta
             (id, transcript_path, file_dev, file_ino, byte_offset, pre_offset_hash, last_seq, redactor_version, ingest_state, model, context_window, usage_json, compaction_gen)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                transcript_path.to_string_lossy().to_string(),
                file_dev.cast_signed(),
                file_ino.cast_signed(),
                byte_offset,
                pre_offset_hash,
                last_seq,
                REDACTOR_VERSION,
                ingest_state_str(final_state),
                model,
                context_window,
                serde_json::to_string(&usage)?,
                compaction_gen
            ],
        )?;
        tx.commit()?;

        Ok(IngestOutcome {
            state: final_state,
            indexed_through: (last_seq > 0).then_some(EventSeq(last_seq)),
            new_events,
        })
    }

    /// Single canonical redacted read path: reads exact raw span from source transcript, parses, and redacts.
    fn read_redacted_event(
        transcript_path: &Path,
        harness: Harness,
        source_offset: u64,
        source_len: u64,
    ) -> Result<(RedactedText, EventPayload), StoreError> {
        let parsed = read_source_line(transcript_path, source_offset, source_len)
            .and_then(|line| parse_line(harness, &line).ok().flatten())
            .ok_or(ReadError::SourceUnavailable)?;
        let redactor = Redactor;
        let text = redactor.redact(&parsed.text_for_index);
        let payload = match parsed.payload {
            EventPayload::Text { .. } => EventPayload::Text {
                text: text.as_str().to_string(),
            },
            EventPayload::Truncated {
                preview,
                original_bytes,
            } => EventPayload::Truncated {
                preview: redactor.redact(&preview).into_inner(),
                original_bytes,
            },
            other @ (EventPayload::Image { .. } | EventPayload::Binary { .. } | EventPayload::Unknown { .. }) => other,
        };
        Ok((text, payload))
    }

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
        let Some(rec) = self.get_session(key)? else {
            return Ok(Vec::new());
        };
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = Self::open_conn(&db_path)?;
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

            let (redacted, _) = Self::read_redacted_event(&rec.transcript_path, rec.harness, off, len)?;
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
        let rec = self
            .get_session(key)?
            .ok_or(StoreError::Read(ReadError::EventNotFound(seq)))?;
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
            return Err(StoreError::Read(ReadError::EventNotFound(seq)));
        }
        let conn = Self::open_conn(&db_path)?;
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
        let (redacted, payload) = Self::read_redacted_event(&rec.transcript_path, rec.harness, off, len)?;
        let total_chars = redacted.char_len();

        let (sliced_payload, next_cursor) = match payload {
            EventPayload::Text { .. } => {
                let (slice, next) = redacted.slice_chars(char_offset, max_chars.max(1));
                (
                    EventPayload::Text {
                        text: slice.to_string(),
                    },
                    next.map(|off| {
                        ReadCursor {
                            redactor_version: REDACTOR_VERSION,
                            char_offset: off,
                        }
                        .encode()
                    }),
                )
            }
            EventPayload::Truncated { original_bytes, .. } => {
                let (slice, next) = redacted.slice_chars(char_offset, max_chars.max(1));
                (
                    EventPayload::Truncated {
                        preview: slice.to_string(),
                        original_bytes,
                    },
                    next.map(|off| {
                        ReadCursor {
                            redactor_version: REDACTOR_VERSION,
                            char_offset: off,
                        }
                        .encode()
                    }),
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
        let Some(rec) = self.get_session(key)? else {
            return Ok(ArtifactTrail::default());
        };
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
            return Ok(ArtifactTrail::default());
        }
        let conn = Self::open_conn(&db_path)?;
        let max_seq = cutoff_max_seq(cutoff);
        let mut stmt = conn.prepare("SELECT effect_json FROM events WHERE seq <= ?1 ORDER BY seq ASC")?;
        let rows = stmt.query_map(params![max_seq], |r| r.get::<_, String>(0))?;
        let mut effects = Vec::new();
        for row in rows {
            let list: Vec<ToolEffect> = serde_json::from_str(&row?)?;
            effects.extend(list);
        }
        Ok(ArtifactTrail::fold(effects))
    }

    pub fn inspect(
        &self,
        key: &SessionKey,
        detail: InspectDetail,
        limit: usize,
        cutoff: ReadCutoff,
        catalog: &ModelCatalog,
    ) -> Result<InspectReport, StoreError> {
        let Some(rec) = self.get_session(key)? else {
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
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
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
        }
        let conn = Self::open_conn(&db_path)?;
        let meta = load_ingest_meta(&conn)?;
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
                    let preview = match Self::read_redacted_event(&rec.transcript_path, rec.harness, off, len) {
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
            let full_trail = self.artifact_trail(key, cutoff)?;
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
        let Some(rec) = self.get_session(key)? else {
            return Ok(Vec::new());
        };
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = Self::open_conn(&db_path)?;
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
            if let Ok((text, _)) = Self::read_redacted_event(&rec.transcript_path, rec.harness, off, len) {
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
        let Some(rec) = self.get_session(key)? else {
            return Ok(Vec::new());
        };
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let conn = Self::open_conn(&db_path)?;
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
            if let Ok((text, _)) = Self::read_redacted_event(&rec.transcript_path, rec.harness, off, len) {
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
        let Some(rec) = self.get_session(key)? else {
            return Ok(None);
        };
        let db_path = self.session_db_path(&rec.db_file);
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = Self::open_conn(&db_path)?;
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

    /// Atomically unlink `sessions/<key>.db` (+ WAL/SHM) and remove registry rows.
    pub fn purge_session(&self, canonical_id: &str) -> Result<bool, StoreError> {
        let conn = Self::open_conn(&self.registry_path)?;
        let db_file: Option<String> = conn
            .query_row(
                "SELECT db_file FROM sessions WHERE canonical_id = ?1",
                params![canonical_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(db_file) = db_file else {
            return Ok(false);
        };
        conn.execute(
            "DELETE FROM call_bindings WHERE canonical_id = ?1",
            params![canonical_id],
        )?;
        conn.execute(
            "DELETE FROM workspace_snapshots WHERE canonical_id = ?1",
            params![canonical_id],
        )?;
        conn.execute("DELETE FROM sessions WHERE canonical_id = ?1", params![canonical_id])?;
        unlink_sqlite_files(&self.session_db_path(&db_file))?;
        Ok(true)
    }

    pub fn purge_older_than(&self, days: u32, clock: &dyn Clock) -> Result<usize, StoreError> {
        let cutoff = clock.now_unix_secs().saturating_sub(u64::from(days) * 86_400);
        let sessions = self.list_sessions()?;
        let mut count = 0usize;
        for s in sessions {
            if s.last_seen_at <= cutoff && self.purge_session(&s.canonical_id)? {
                count = count.saturating_add(1);
            }
        }
        Ok(count)
    }

    pub fn purge_all(&self) -> Result<usize, StoreError> {
        let sessions = self.list_sessions()?;
        let mut count = 0usize;
        for s in sessions {
            if self.purge_session(&s.canonical_id)? {
                count = count.saturating_add(1);
            }
        }
        Ok(count)
    }
}

#[derive(Clone, Debug)]
pub struct MeterInputs {
    pub started_at: u64,
    pub model: Option<String>,
    pub context_window: Option<u64>,
    pub usage: SessionUsage,
}

struct StoredIngestMeta {
    transcript_path: String,
    file_dev: u64,
    file_ino: u64,
    byte_offset: u64,
    pre_offset_hash: String,
    last_seq: u64,
    redactor_version: u32,
    model: Option<String>,
    context_window: Option<u64>,
    usage: SessionUsage,
    compaction_gen: u32,
}

/// Connections that switch a new file to WAL together block each other, and SQLite then returns
/// `SQLITE_BUSY` at once, without waiting for the busy timeout.
fn switch_to_wal(conn: &Connection) -> Result<(), StoreError> {
    let started = Instant::now();
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) && started.elapsed() < BUSY_TIMEOUT => {
                thread::sleep(Duration::from_millis(1));
            }
            switched => return Ok(switched?),
        }
    }
}

fn load_ingest_meta(conn: &Connection) -> Result<Option<StoredIngestMeta>, StoreError> {
    let row = conn
        .query_row(
            "SELECT transcript_path, file_dev, file_ino, byte_offset, pre_offset_hash, last_seq, redactor_version, model, context_window, usage_json, compaction_gen
             FROM ingest_meta WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?.cast_unsigned(),
                    r.get::<_, i64>(2)?.cast_unsigned(),
                    r.get::<_, u64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, u64>(5)?,
                    r.get::<_, u32>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<u64>>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, u32>(10)?,
                ))
            },
        )
        .optional()?;
    let Some((
        transcript_path,
        file_dev,
        file_ino,
        byte_offset,
        pre_offset_hash,
        last_seq,
        redactor_version,
        model,
        context_window,
        usage_json,
        compaction_gen,
    )) = row
    else {
        return Ok(None);
    };
    let usage = serde_json::from_str(&usage_json)?;
    Ok(Some(StoredIngestMeta {
        transcript_path,
        file_dev,
        file_ino,
        byte_offset,
        pre_offset_hash,
        last_seq,
        redactor_version,
        model,
        context_window,
        usage,
        compaction_gen,
    }))
}

/// Confirms every effect of a call. A call ID that turns up again means its latest event.
fn confirm_tool_call(tx: &Transaction<'_>, call_id: &str) -> Result<(), StoreError> {
    let calls = tx
        .prepare_cached(
            "SELECT event_seq, effect_idx FROM tool_calls WHERE call_id = ?1
             AND event_seq = (SELECT MAX(event_seq) FROM tool_calls WHERE call_id = ?1)",
        )?
        .query_map(params![call_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, usize>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let Some(&(seq, _)) = calls.first() else {
        return Ok(());
    };
    let json: String = tx.query_row("SELECT effect_json FROM events WHERE seq = ?1", params![seq], |r| {
        r.get(0)
    })?;
    let mut effects: Vec<ToolEffect> = serde_json::from_str(&json)?;
    for (_, idx) in calls {
        if let Some(
            ToolEffect::Read { status, .. }
            | ToolEffect::Edit { status, .. }
            | ToolEffect::Create { status, .. }
            | ToolEffect::Exec { status, .. },
        ) = effects.get_mut(idx)
        {
            *status = EffectStatus::Confirmed;
        }
    }
    tx.execute(
        "UPDATE events SET effect_json = ?2 WHERE seq = ?1",
        params![seq, serde_json::to_string(&effects)?],
    )?;
    Ok(())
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

fn read_source_line(transcript_path: &Path, offset: u64, len: u64) -> Option<String> {
    let mut file = File::open(transcript_path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut line = String::new();
    file.take(len).read_to_string(&mut line).ok()?;
    (line.len() as u64 == len).then_some(line)
}

fn payload_kind_str(p: &EventPayload) -> &'static str {
    match p {
        EventPayload::Text { .. } => "text",
        EventPayload::Image { .. } => "image",
        EventPayload::Binary { .. } => "binary",
        EventPayload::Truncated { .. } => "truncated",
        EventPayload::Unknown { .. } => "unknown",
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

fn hash_prefix_before_offset(path: &Path, offset: u64) -> Result<String, StoreError> {
    if offset == 0 {
        return Ok("0".to_string());
    }
    let mut file = File::open(path)?;
    let mut hash = 0xcbf29ce484222325u64;
    // Hash head (up to 512 bytes) and tail before offset (up to 512 bytes) to detect rewrites/forks quickly.
    let head_len = offset.min(512) as usize;
    let mut head = vec![0u8; head_len];
    file.read_exact(&mut head)?;
    hash = fnv1a64_update(hash, &head);

    if offset > 512 {
        let tail_start = offset.saturating_sub(512);
        file.seek(SeekFrom::Start(tail_start))?;
        let mut tail = [0u8; 512];
        file.read_exact(&mut tail)?;
        hash = fnv1a64_update(hash, &tail);
    }
    Ok(format!("{hash:016x}"))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_update(0xcbf29ce484222325, bytes)
}

fn fnv1a64_update(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn ensure_dir_0700(dir: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn set_file_0600(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn unlink_sqlite_files(db_path: &Path) -> Result<(), StoreError> {
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.to_string_lossy()));
        if p.exists() {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the tests change an archive behind the store's back"
)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::TempDir;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            self.0
        }
    }

    fn agy_row(row: serde_json::Value) -> String {
        format!("{row}\n")
    }

    fn prompt_row(text: &str) -> String {
        agy_row(json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text}))
    }

    fn query(text: &str, mode: SearchMode) -> SearchQuery {
        SearchQuery {
            query: text.into(),
            mode,
            provenance: None,
            limit: 10,
            cutoff: ReadCutoff::Live,
        }
    }

    fn search(store: &ArchiveStore, key: &SessionKey, query: &SearchQuery) -> Vec<SearchHit> {
        store.search(key, query, PolicyLimits::default()).unwrap()
    }

    /// A store of its own holding one `agy` session with these rows.
    fn ingested(tmp: &TempDir, name: &str, rows: &str) -> (ArchiveStore, SessionKey) {
        let transcript = tmp.path().join(format!("{name}.jsonl"));
        fs::write(&transcript, rows).unwrap();
        let store = ArchiveStore::open(tmp.path().join(name)).unwrap();
        let key = SessionKey::Agy {
            conversation_id: name.into(),
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        (store, key)
    }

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
    fn the_archive_keeps_no_copy_of_what_was_said() {
        let said = "seven purple walruses juggle quietly";
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row(said));
        assert_eq!(search(&store, &key, &query("walruses", SearchMode::Fts)).len(), 1);

        let files = [&store.state_dir, &store.sessions_dir].map(|dir| fs::read_dir(dir).unwrap());
        for file in files.into_iter().flatten().map(|entry| entry.unwrap().path()) {
            if file.is_file() {
                let text = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
                assert!(!text.contains(said), "{}", file.display());
            }
        }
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
    fn a_session_gets_back_its_own_latest_workspace_snapshot() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = |id: &str| SessionKey::Agy {
            conversation_id: id.into(),
        };
        let on = |branch: &str| WorkspaceSnapshot::Clean {
            branch: Some(branch.into()),
            head: "abc1234".into(),
        };
        for (session, branch, taken_at) in [("a", "first", 100), ("a", "second", 200), ("b", "other", 300)] {
            store
                .record_workspace_snapshot(&key(session), &on(branch), &FixedClock(taken_at))
                .unwrap();
        }
        let latest = |session, before| store.latest_workspace_snapshot(&key(session), before).unwrap();
        assert_eq!(latest("a", None), Some(on("second")));
        assert_eq!(latest("a", Some(150)), Some(on("first")));
        assert_eq!(latest("c", None), None);
    }

    #[test]
    fn tools_claude_runs_from_its_repl_reach_the_trail_but_not_the_meter() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("repl.jsonl");
        fs::write(&transcript, include_str!("../../../tests/fixtures/claude_repl.jsonl")).unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Claude {
            session_id: "sess-repl".into(),
            agent_id: None,
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();

        assert_eq!(
            store.artifact_trail(&key, ReadCutoff::Live).unwrap().entries,
            [ToolEffect::Edit {
                path: "/repo/src/client.rs".into(),
                status: EffectStatus::Confirmed
            }]
        );
        let meter = store.load_meter_inputs(&key).unwrap().unwrap();
        assert_eq!(meter.model.as_deref(), Some("claude-opus-5-6"));
        assert_eq!(meter.usage.turns, 1);
        assert_eq!(meter.usage.last().unwrap().context_tokens, 42_000);
        assert_eq!(meter.usage.cumulative.output_tokens, 90);
    }

    #[test]
    fn an_archive_from_an_older_parser_is_rebuilt() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("rollout.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/codex_script_tools.jsonl"),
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

        assert!(store.claim_meter_turn(&key, 500).unwrap());

        let rec = store.get_session(&key).unwrap().unwrap();
        let conn = Connection::open(store.session_db_path(&rec.db_file)).unwrap();
        conn.execute("UPDATE events SET effect_json = '[]'", []).unwrap();
        conn.execute(
            "ALTER TABLE ingest_meta RENAME COLUMN usage_json TO cumulative_usage_json",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 0).unwrap();
        drop(conn);

        let rebuilt = store.ingest_session(&key, &transcript, &FixedClock(102)).unwrap();
        assert_eq!(rebuilt.new_events, first.new_events);
        assert_eq!(store.artifact_trail(&key, ReadCutoff::Live).unwrap().entries.len(), 4);
        assert!(
            store.claim_meter_turn(&key, 1).unwrap(),
            "the meter stays silent after a rebuild"
        );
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
        let events = store.load_redacted_events(&key, ReadCutoff::Live).unwrap();
        let texts: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
        let expected: Vec<String> = (0..ROWS).map(|row| format!("row {row}")).collect();
        assert_eq!(texts, expected);
    }

    #[test]
    fn a_rebuild_that_fails_keeps_the_old_archive_and_runs_again() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        let record = store.get_session(&key).unwrap().unwrap();
        Connection::open(store.session_db_path(&record.db_file))
            .unwrap()
            .execute("UPDATE ingest_meta SET redactor_version = redactor_version - 1", [])
            .unwrap();

        // A directory opens like a file and fails when it is read, after the old archive is dropped.
        store.ingest_session(&key, tmp.path(), &FixedClock(100)).unwrap_err();
        assert!(
            store.load_meter_inputs(&key).unwrap().is_some(),
            "the old archive is gone"
        );

        let rebuilt = store
            .ingest_session(&key, &record.transcript_path, &FixedClock(100))
            .unwrap();
        assert_eq!(rebuilt.state, IngestState::RotatedOrTruncated);
        assert_eq!(rebuilt.new_events, 1);
    }

    #[test]
    fn a_new_state_dir_can_be_opened_by_several_connections_at_once() {
        const OPENERS: usize = 4;
        let tmp = TempDir::new().unwrap();
        for round in 0..300 {
            let state_dir = tmp.path().join(round.to_string());
            let start = Barrier::new(OPENERS);
            thread::scope(|scope| {
                for _ in 0..OPENERS {
                    scope.spawn(|| {
                        start.wait();
                        ArchiveStore::open(&state_dir).map(drop).unwrap();
                    });
                }
            });
        }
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
            let record = store.get_session(&key).unwrap().unwrap();
            let db = store.session_db_path(&record.db_file);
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
        let record = store.get_session(&key).unwrap().unwrap();
        Connection::open(store.session_db_path(&record.db_file))
            .unwrap()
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
    fn an_archive_from_an_older_redactor_is_rebuilt() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        let record = store.get_session(&key).unwrap().unwrap();
        Connection::open(store.session_db_path(&record.db_file))
            .unwrap()
            .execute("UPDATE ingest_meta SET redactor_version = redactor_version - 1", [])
            .unwrap();

        let rebuilt = store
            .ingest_session(&key, &record.transcript_path, &FixedClock(100))
            .unwrap();
        assert_eq!(rebuilt.new_events, 1);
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
        assert_eq!(store.load_meter_inputs(&codex).unwrap().unwrap().usage.turns, 1);

        let claude = SessionKey::Claude {
            session_id: "s1".into(),
            agent_id: None,
        };
        let image = json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "image", "source": {"media_type": "image/png"}}]}});
        assert_eq!(ingest(&claude, image).indexed_through, Some(EventSeq(1)));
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

    #[cfg(unix)]
    #[test]
    fn only_its_owner_can_open_the_archive() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        let record = store.get_session(&key).unwrap().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        assert_eq!(mode(&store.state_dir), 0o700);
        assert_eq!(mode(&store.sessions_dir), 0o700);
        assert_eq!(mode(&store.registry_path), 0o600);
        assert_eq!(mode(&store.session_db_path(&record.db_file)), 0o600);
    }

    #[test]
    fn purge_unlinks_per_session_db_atomically() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("codex.jsonl");
        fs::write(&transcript, include_str!("../../../tests/fixtures/codex_sample.jsonl")).unwrap();

        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Codex {
            thread_id: "t-purge".into(),
        };
        store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
        let rec = store.get_session(&key).unwrap().unwrap();
        let db_path = store.session_db_path(&rec.db_file);
        assert!(db_path.exists());

        assert!(store.purge_session(&rec.canonical_id).unwrap());
        assert!(!db_path.exists());
        assert!(store.get_session(&key).unwrap().is_none());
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

        let trail = store.artifact_trail(&key, ReadCutoff::Live).unwrap();
        let lines: Vec<String> = trail.entries.iter().map(ToolEffect::render_line).collect();
        assert_eq!(
            lines,
            [
                "exec (Confirmed) cd /repo && echo x > a1.rs && echo x > a2.rs",
                "edit (Confirmed) /repo/a1.rs",
                "edit (Confirmed) /repo/a2.rs",
                "exec (Attempted) cd /repo && echo x > b1.rs && echo x > b2.rs",
                "edit (Attempted) /repo/b1.rs",
                "edit (Attempted) /repo/b2.rs",
            ]
        );
    }

    #[test]
    fn purging_by_age_keeps_the_sessions_seen_since() {
        const DAY: u64 = 86_400;
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let transcript = tmp.path().join("session.jsonl");
        fs::write(&transcript, prompt_row("hello")).unwrap();
        for day in [10, 20, 25] {
            let key = SessionKey::Agy {
                conversation_id: format!("day-{day}"),
            };
            store.ingest_session(&key, &transcript, &FixedClock(day * DAY)).unwrap();
        }
        let left = || -> Vec<String> {
            let sessions = store.list_sessions().unwrap();
            sessions.into_iter().map(|session| session.canonical_id).collect()
        };

        assert_eq!(store.purge_older_than(14, &FixedClock(30 * DAY)).unwrap(), 1);
        assert_eq!(left(), ["agy:day-25", "agy:day-20"]);
        assert_eq!(store.purge_all().unwrap(), 2);
        assert!(left().is_empty());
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
