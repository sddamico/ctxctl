//! SQLite archive storage (`registry.db` + per-session `sessions/<key>.db`),
//! single redacted `SourceReader` path, and contentless word + trigram FTS5 indexes.

#![deny(
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "the frontend decides what to print; `ctxctl mcp` and the hooks answer on stdout"
)]

mod connection;
mod ingest;
mod query;
mod registry;
mod session_archive;
mod source;
#[cfg(test)]
mod testing;

use std::path::PathBuf;

use ctxctl_domain::{ReadError, SearchError};
use rusqlite::ErrorCode;
use thiserror::Error;

use connection::ensure_dir_0700;
use source::fnv1a64;

pub use ingest::IngestOutcome;
pub use query::{EventCounts, EventOrder, RecordedUsage, StoredRedactedEvent};
pub use registry::{CallBinding, SessionRecord};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("no transcript for `{0}`")]
    TranscriptNotFound(String),
    #[error("another process is writing to the archive")]
    Busy,
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error(transparent)]
    Search(#[from] SearchError),
    #[error(transparent)]
    Sqlite(rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        if err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
            Self::Busy
        } else {
            Self::Sqlite(err)
        }
    }
}

/// Manages `registry.db` and per-session `sessions/<hash>.db` archives under `state_dir`.
pub struct ArchiveStore {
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
            sessions_dir,
            registry_path,
        };
        store.init_registry()?;
        Ok(store)
    }

    pub(crate) fn session_db_name(canonical_id: &str) -> String {
        format!("{:016x}.db", fnv1a64(canonical_id.as_bytes()))
    }

    pub(crate) fn session_db_path(&self, db_file: &str) -> PathBuf {
        self.sessions_dir.join(db_file)
    }
}
