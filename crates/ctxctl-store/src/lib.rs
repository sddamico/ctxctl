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

use std::path::{Path, PathBuf};

use ctxctl_domain::ReadError;
use thiserror::Error;

use connection::ensure_dir_0700;
use source::fnv1a64;

pub use ingest::IngestOutcome;
pub use query::{MeterInputs, StoredRedactedEvent};
pub use registry::{CallBinding, SessionRecord};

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

    pub(crate) fn session_db_name(canonical_id: &str) -> String {
        format!("{:016x}.db", fnv1a64(canonical_id.as_bytes()))
    }

    pub(crate) fn session_db_path(&self, db_file: &str) -> PathBuf {
        self.sessions_dir.join(db_file)
    }
}
