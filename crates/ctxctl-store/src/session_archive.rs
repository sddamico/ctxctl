//! One session's file in `sessions/`: its name, its schema, its checkpoint and the open file.

use std::fs;
use std::io;
use std::path::PathBuf;

use ctxctl_domain::{Harness, REDACTOR_VERSION, ReadCutoff, SessionKey};
use ctxctl_transcript::parser_version;
use rusqlite::{Connection, OptionalExtension, Transaction};

use crate::connection::open_conn;
use crate::source::fnv1a64;
use crate::{ArchiveStore, SessionRecord, StoreError};

/// Version of an archive's tables and of what `ingest_session` puts in them. Raise it when either
/// changes, so archives made by the old code are replaced.
pub const SCHEMA_VERSION: u32 = 5;

/// The code that made an archive, the oldest first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct MadeBy {
    pub schema: u32,
    pub parser: u32,
    pub redactor: u32,
}

impl MadeBy {
    pub fn this_build(harness: Harness) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            parser: parser_version(harness),
            redactor: REDACTOR_VERSION,
        }
    }

    /// An upgrade leaves the MCP servers of open sessions running the old code while their hooks run the
    /// new. With the versions in its name, each has an archive of its own, and neither rebuilds the other's.
    fn file_name(self, canonical_id: &str) -> String {
        let Self {
            schema,
            parser,
            redactor,
        } = self;
        format!("{}-{schema}.{parser}.{redactor}.db", session_prefix(canonical_id))
    }

    /// `None` for a file that this build can't tell the age of.
    fn from_file_name(name: &str, canonical_id: &str) -> Option<Self> {
        let (stem, _) = name.strip_prefix(&session_prefix(canonical_id))?.split_once(".db")?;
        if stem.is_empty() {
            // 0.1.14 and earlier put no versions in the name.
            return Some(Self::default());
        }
        let versions: Result<Vec<u32>, _> = stem.strip_prefix('-')?.split('.').map(str::parse).collect();
        let [schema, parser, redactor] = versions.ok()?.try_into().ok()?;
        Some(Self {
            schema,
            parser,
            redactor,
        })
    }
}

/// What the names of all of a session's files start with.
pub(crate) fn session_prefix(canonical_id: &str) -> String {
    format!("{:016x}", fnv1a64(canonical_id.as_bytes()))
}

/// A session's archive as it was at a cutoff, opened once for all that one call reads from it.
pub struct SessionArchive {
    pub(crate) record: SessionRecord,
    /// Its views hide what came after the cutoff, so a query can't forget to.
    pub(crate) conn: Connection,
}

impl ArchiveStore {
    /// `None` for a session that was never registered, or whose first rows no ingest has committed yet.
    pub fn archive_at(&self, key: &SessionKey, cutoff: ReadCutoff) -> Result<Option<SessionArchive>, StoreError> {
        let Some(record) = self.get_session(key)? else {
            return Ok(None);
        };
        let db_path = self.archive_path(key);
        if !db_path.exists() {
            return Ok(None);
        }
        let conn = open_conn(&db_path)?;
        if !conn
            .prepare("SELECT 1 FROM sqlite_master WHERE name = 'ingest_meta'")?
            .exists([])?
        {
            return Ok(None);
        }
        hide_after(&conn, cutoff)?;
        Ok(Some(SessionArchive { record, conn }))
    }

    pub(crate) fn archive_path(&self, key: &SessionKey) -> PathBuf {
        let name = MadeBy::this_build(key.harness()).file_name(&key.canonical_id());
        self.sessions_dir.join(name)
    }

    /// Deletes the session's archives from every version of ctxctl, and returns whether there were any.
    pub(crate) fn remove_archives(&self, canonical_id: &str) -> Result<bool, StoreError> {
        self.remove_archives_if(canonical_id, |_| true)
    }

    /// Leaves a newer version's alone, because that version may still be in use.
    pub(crate) fn remove_older_archives(&self, key: &SessionKey) -> Result<bool, StoreError> {
        let this_build = MadeBy::this_build(key.harness());
        self.remove_archives_if(&key.canonical_id(), |made_by| {
            made_by.is_some_and(|made_by| made_by < this_build)
        })
    }

    fn remove_archives_if(
        &self,
        canonical_id: &str,
        chosen: impl Fn(Option<MadeBy>) -> bool,
    ) -> Result<bool, StoreError> {
        let prefix = session_prefix(canonical_id);
        let mut found = false;
        for file in fs::read_dir(&self.sessions_dir)? {
            let file = file?;
            let name = file.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with(&prefix) || !chosen(MadeBy::from_file_name(&name, canonical_id)) {
                continue;
            }
            match fs::remove_file(file.path()) {
                // SQLite removes the files beside a database when its last connection closes.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                removed => removed?,
            }
            found = true;
        }
        Ok(found)
    }
}

/// SQLite looks a name up among the temporary views first, so each of these takes its table's place.
fn hide_after(conn: &Connection, cutoff: ReadCutoff) -> Result<(), StoreError> {
    let last = match cutoff {
        ReadCutoff::Live => i64::MAX,
        ReadCutoff::At(seq) => i64::try_from(seq.0).unwrap_or(i64::MAX),
    };
    conn.execute_batch(&format!(
        "CREATE TEMP VIEW events AS SELECT * FROM main.events WHERE seq <= {last};
         CREATE TEMP VIEW replies AS SELECT * FROM main.replies WHERE seq <= {last};
         CREATE TEMP VIEW skipped_rows AS SELECT * FROM main.skipped_rows WHERE seq <= {last};
         CREATE TEMP VIEW model_changes AS SELECT * FROM main.model_changes WHERE seq <= {last};
         CREATE TEMP VIEW tool_calls AS
            SELECT call_id, event_seq, effect_idx, iif(confirmed_seq <= {last}, confirmed_seq, NULL) AS confirmed_seq
            FROM main.tool_calls WHERE event_seq <= {last};"
    ))?;
    Ok(())
}

/// `seq` is the event that a row came with, or the one before it if the row holds none.
pub(crate) fn init_session_db(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS ingest_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            transcript_path TEXT NOT NULL,
            file_dev INTEGER NOT NULL,
            file_ino INTEGER NOT NULL,
            byte_offset INTEGER NOT NULL,
            pre_offset_hash TEXT NOT NULL,
            last_seq INTEGER NOT NULL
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
            confirmed_seq INTEGER,
            PRIMARY KEY (call_id, event_seq, effect_idx)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS model_changes (
            id INTEGER PRIMARY KEY,
            seq INTEGER NOT NULL,
            model TEXT,
            context_window INTEGER
        );
        CREATE TABLE IF NOT EXISTS replies (
            id INTEGER PRIMARY KEY,
            seq INTEGER NOT NULL,
            reply_id TEXT NOT NULL,
            model TEXT,
            usage_json TEXT NOT NULL,
            turn INTEGER NOT NULL,
            earlier_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS skipped_rows (
            reason TEXT NOT NULL,
            kind TEXT NOT NULL,
            seq INTEGER NOT NULL,
            row_count INTEGER NOT NULL,
            PRIMARY KEY (reason, kind, seq)
        ) WITHOUT ROWID;
        CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(content, tokenize='unicode61', content='');
        CREATE VIRTUAL TABLE IF NOT EXISTS events_trigram USING fts5(content, tokenize='trigram', content='', detail=none, columnsize=0);",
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
         DROP TABLE IF EXISTS model_changes;
         DROP TABLE IF EXISTS replies;
         DROP TABLE IF EXISTS skipped_rows;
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
}

pub(crate) fn load_ingest_meta(conn: &Connection) -> Result<Option<StoredIngestMeta>, StoreError> {
    let meta = conn
        .query_row(
            "SELECT transcript_path, file_dev, file_ino, byte_offset, pre_offset_hash, last_seq
             FROM ingest_meta WHERE id = 1",
            [],
            |r| {
                Ok(StoredIngestMeta {
                    transcript_path: r.get(0)?,
                    file_dev: r.get::<_, i64>(1)?.cast_unsigned(),
                    file_ino: r.get::<_, i64>(2)?.cast_unsigned(),
                    byte_offset: r.get(3)?,
                    pre_offset_hash: r.get(4)?,
                    last_seq: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(meta)
}
