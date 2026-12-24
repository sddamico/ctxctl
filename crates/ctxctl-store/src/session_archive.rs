//! One session's `sessions/<key>.db`: its schema, its checkpoint and the open file.

use ctxctl_domain::{SessionKey, SessionUsage};
use rusqlite::{Connection, OptionalExtension, Transaction};

use crate::connection::open_conn;
use crate::{ArchiveStore, SessionRecord, StoreError};

/// A session's archive, opened once for all that one call reads from it.
pub(crate) struct SessionArchive {
    pub(crate) record: SessionRecord,
    pub(crate) conn: Connection,
}

impl ArchiveStore {
    /// `None` for a session that was never registered or has no file yet.
    pub(crate) fn open_archive(&self, key: &SessionKey) -> Result<Option<SessionArchive>, StoreError> {
        let Some(record) = self.get_session(key)? else {
            return Ok(None);
        };
        let db_path = self.session_db_path(&record.db_file);
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = open_conn(&db_path)?;
        Ok(Some(SessionArchive { record, conn }))
    }
}

pub(crate) fn init_session_db(tx: &Transaction<'_>) -> Result<(), StoreError> {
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
pub(crate) fn reset_session_db(tx: &Transaction<'_>) -> Result<(), StoreError> {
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
    init_session_db(tx)
}

pub(crate) struct StoredIngestMeta {
    pub(crate) transcript_path: String,
    pub(crate) file_dev: u64,
    pub(crate) file_ino: u64,
    pub(crate) byte_offset: u64,
    pub(crate) pre_offset_hash: String,
    pub(crate) last_seq: u64,
    pub(crate) redactor_version: u32,
    pub(crate) model: Option<String>,
    pub(crate) context_window: Option<u64>,
    pub(crate) usage: SessionUsage,
    pub(crate) compaction_gen: u32,
}

pub(crate) fn load_ingest_meta(conn: &Connection) -> Result<Option<StoredIngestMeta>, StoreError> {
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
