//! What the tests of several modules set up.

use std::fs;

use ctxctl_domain::{Clock, PolicyLimits, ReadCutoff, SearchHit, SearchMode, SearchQuery, SessionKey};
use serde_json::json;
use tempfile::TempDir;

use crate::{ArchiveStore, SessionArchive};

pub(crate) struct FixedClock(pub(crate) u64);
impl Clock for FixedClock {
    fn now_unix_secs(&self) -> u64 {
        self.0
    }
}

pub(crate) fn agy_row(row: serde_json::Value) -> String {
    format!("{row}\n")
}

pub(crate) fn prompt_row(text: &str) -> String {
    agy_row(json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "content": text}))
}

pub(crate) fn query(text: &str, mode: SearchMode) -> SearchQuery {
    SearchQuery {
        query: text.into(),
        mode,
        provenance: None,
        limit: 10,
    }
}

pub(crate) fn live(store: &ArchiveStore, key: &SessionKey) -> SessionArchive {
    store.archive_at(key, ReadCutoff::Live).unwrap().unwrap()
}

pub(crate) fn search(store: &ArchiveStore, key: &SessionKey, query: &SearchQuery) -> Vec<SearchHit> {
    live(store, key).search(query, PolicyLimits::default()).unwrap().hits
}

/// A store of its own holding one `agy` session with these rows.
pub(crate) fn ingested(tmp: &TempDir, name: &str, rows: &str) -> (ArchiveStore, SessionKey) {
    let transcript = tmp.path().join(format!("{name}.jsonl"));
    fs::write(&transcript, rows).unwrap();
    let store = ArchiveStore::open(tmp.path().join(name)).unwrap();
    let key = SessionKey::Agy {
        conversation_id: name.into(),
    };
    store.ingest_session(&key, &transcript, &FixedClock(100)).unwrap();
    (store, key)
}
