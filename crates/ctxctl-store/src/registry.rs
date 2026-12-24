//! `registry.db`: the sessions, the tool calls bound to them, their workspace snapshots and the meter's last turn.

use std::path::{Path, PathBuf};

use ctxctl_domain::{Clock, Harness, ReadError, SessionKey, WorkspaceSnapshot};
use rusqlite::{OptionalExtension, Row, params};

use crate::connection::{open_conn, unlink_sqlite_files};
use crate::{ArchiveStore, StoreError};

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

impl SessionRecord {
    fn from_row(row: &Row<'_>) -> Result<Self, StoreError> {
        let key_json: String = row.get("session_key_json")?;
        let transcript_path: String = row.get("transcript_path")?;
        let session_key: SessionKey = serde_json::from_str(&key_json)?;
        Ok(Self {
            canonical_id: row.get("canonical_id")?,
            harness: session_key.harness(),
            session_key,
            db_file: row.get("db_file")?,
            transcript_path: PathBuf::from(transcript_path),
            started_at: row.get("started_at")?,
            last_seen_at: row.get("last_seen_at")?,
            last_meter_turn: row.get("last_meter_turn")?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct CallBinding {
    pub session_key: SessionKey,
    pub transcript_path: PathBuf,
}

impl ArchiveStore {
    pub(crate) fn init_registry(&self) -> Result<(), StoreError> {
        let conn = open_conn(&self.registry_path)?;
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

        let conn = open_conn(&self.registry_path)?;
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
        let conn = open_conn(&self.registry_path)?;
        let mut stmt = conn.prepare(
            "SELECT canonical_id, harness, session_key_json, db_file, transcript_path, started_at, last_seen_at, last_meter_turn
             FROM sessions WHERE canonical_id = ?1",
        )?;
        let mut rows = stmt.query_and_then(params![canonical_id], SessionRecord::from_row)?;
        rows.next().transpose()
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        let conn = open_conn(&self.registry_path)?;
        let mut stmt = conn.prepare(
            "SELECT canonical_id, session_key_json, db_file, transcript_path, started_at, last_seen_at, last_meter_turn
             FROM sessions ORDER BY last_seen_at DESC",
        )?;
        let rows = stmt.query_and_then([], SessionRecord::from_row)?;
        rows.collect()
    }

    pub fn record_call_binding(
        &self,
        tool_use_id: &str,
        key: &SessionKey,
        transcript_path: &Path,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        self.register_session(key, transcript_path, clock)?;
        let conn = open_conn(&self.registry_path)?;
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
        let conn = open_conn(&self.registry_path)?;
        let row = conn
            .query_row(
                "SELECT session_key_json, transcript_path FROM call_bindings WHERE tool_use_id = ?1",
                params![tool_use_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((key_json, tpath)) = row else {
            return Ok(None);
        };
        Ok(Some(CallBinding {
            session_key: serde_json::from_str(&key_json)?,
            transcript_path: PathBuf::from(tpath),
        }))
    }

    pub fn record_workspace_snapshot(
        &self,
        key: &SessionKey,
        snapshot: &WorkspaceSnapshot,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let conn = open_conn(&self.registry_path)?;
        let json = serde_json::to_string(snapshot)?;
        conn.execute(
            "INSERT INTO workspace_snapshots (canonical_id, captured_at, snapshot_json) VALUES (?1, ?2, ?3)",
            params![key.canonical_id(), clock.now_unix_secs(), json],
        )?;
        Ok(())
    }

    pub fn latest_workspace_snapshot(&self, key: &SessionKey) -> Result<Option<WorkspaceSnapshot>, StoreError> {
        let conn = open_conn(&self.registry_path)?;
        let json: Option<String> = conn
            .query_row(
                "SELECT snapshot_json FROM workspace_snapshots
                 WHERE canonical_id = ?1
                 ORDER BY captured_at DESC, id DESC LIMIT 1",
                params![key.canonical_id()],
                |r| r.get(0),
            )
            .optional()?;
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    /// Atomically claim meter emission for `turn` so parallel hooks never emit duplicate meter lines.
    pub fn claim_meter_turn(&self, key: &SessionKey, turn: u32) -> Result<bool, StoreError> {
        let conn = open_conn(&self.registry_path)?;
        let changed = conn.execute(
            "UPDATE sessions SET last_meter_turn = ?2 WHERE canonical_id = ?1 AND last_meter_turn < ?2",
            params![key.canonical_id(), turn],
        )?;
        Ok(changed > 0)
    }

    /// A rebuilt archive counts its turns again from the start.
    pub(crate) fn reset_meter_turn(&self, key: &SessionKey) -> Result<(), StoreError> {
        let conn = open_conn(&self.registry_path)?;
        conn.execute(
            "UPDATE sessions SET last_meter_turn = 0 WHERE canonical_id = ?1",
            params![key.canonical_id()],
        )?;
        Ok(())
    }

    /// Atomically unlink `sessions/<key>.db` (+ WAL/SHM) and remove registry rows.
    pub fn purge_session(&self, canonical_id: &str) -> Result<bool, StoreError> {
        let conn = open_conn(&self.registry_path)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    use crate::testing::{FixedClock, prompt_row};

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
        let latest = |session| store.latest_workspace_snapshot(&key(session)).unwrap();
        assert_eq!(latest("a"), Some(on("second")));
        assert_eq!(latest("c"), None);
    }

    #[test]
    fn a_snapshot_that_0_1_14_stored_still_reads() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = SessionKey::Agy {
            conversation_id: "a".into(),
        };
        open_conn(&store.registry_path)
            .unwrap()
            .execute(
                "INSERT INTO workspace_snapshots (canonical_id, captured_at, snapshot_json) VALUES (?1, 100, ?2)",
                params![
                    key.canonical_id(),
                    r#"{"state":"dirty","branch":"main","head":"abc1234","changed_paths":["a.rs"]}"#
                ],
            )
            .unwrap();
        assert_eq!(
            store.latest_workspace_snapshot(&key).unwrap(),
            Some(WorkspaceSnapshot::Dirty {
                branch: Some("main".into()),
                head: "abc1234".into(),
                changed_paths: vec!["a.rs".into()],
                changed_count: None,
            })
        );
    }

    #[test]
    fn purge_unlinks_per_session_db_atomically() {
        let tmp = TempDir::new().unwrap();
        let transcript = tmp.path().join("codex.jsonl");
        fs::write(
            &transcript,
            include_str!("../../../tests/fixtures/transcripts/codex_sample.jsonl"),
        )
        .unwrap();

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
}
