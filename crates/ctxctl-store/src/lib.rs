//! SQLite archive storage (`registry.db` + per-session `sessions/<key>.db`),
//! single redacted `SourceReader` path, and contentless word + trigram FTS5 indexes.

pub use ctxctl_domain::{IngestState, ReadCutoff, ReadError, SessionKey};
