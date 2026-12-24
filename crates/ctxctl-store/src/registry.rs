//! `registry.db`: the sessions, the tool calls bound to them, their workspace snapshots and the meter's last turn.

use std::fs;
use std::path::{Path, PathBuf};

use ctxctl_domain::{Clock, Harness, SessionKey, WorkspaceSnapshot};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::connection::{begin_write, open_conn, unlink_sqlite_files};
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

    /// Records which transcript the session's archive now reads. A rebuilt archive counts its turns
    /// again from the start.
    pub(crate) fn register_archive(
        &self,
        key: &SessionKey,
        transcript_path: &Path,
        rebuilt: bool,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let mut conn = open_conn(&self.registry_path)?;
        let tx = begin_write(&mut conn)?;
        register_session(&tx, key, transcript_path, clock)?;
        tx.execute(
            "UPDATE sessions SET transcript_path = ?2, last_meter_turn = iif(?3, 0, last_meter_turn)
             WHERE canonical_id = ?1",
            params![key.canonical_id(), transcript_path.to_string_lossy(), rebuilt],
        )?;
        Ok(tx.commit()?)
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
        let mut conn = open_conn(&self.registry_path)?;
        let tx = begin_write(&mut conn)?;
        register_session(&tx, key, transcript_path, clock)?;
        let key_json = serde_json::to_string(key)?;
        tx.execute(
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
        Ok(tx.commit()?)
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
        transcript_path: &Path,
        snapshot: &WorkspaceSnapshot,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let mut conn = open_conn(&self.registry_path)?;
        let tx = begin_write(&mut conn)?;
        register_session(&tx, key, transcript_path, clock)?;
        let json = serde_json::to_string(snapshot)?;
        tx.execute(
            "INSERT INTO workspace_snapshots (canonical_id, captured_at, snapshot_json) VALUES (?1, ?2, ?3)",
            params![key.canonical_id(), clock.now_unix_secs(), json],
        )?;
        Ok(tx.commit()?)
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

    /// Deletes the session's archive and everything the registry holds about it, and returns whether
    /// there was anything.
    pub fn purge_session(&self, canonical_id: &str) -> Result<bool, StoreError> {
        self.purge(|tx| {
            let had_archive = unlink_sqlite_files(&self.session_db_path(&Self::session_db_name(canonical_id)))?;
            let mut rows = 0usize;
            for table in SESSION_TABLES {
                let sql = format!("DELETE FROM {table} WHERE canonical_id = ?1");
                rows = rows.saturating_add(tx.execute(&sql, params![canonical_id])?);
            }
            Ok(had_archive || rows > 0)
        })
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

    /// Deletes every archive, and every row whether or not its session is still registered. Returns how
    /// many sessions were.
    pub fn purge_all(&self) -> Result<usize, StoreError> {
        self.purge(|tx| {
            for file in fs::read_dir(&self.sessions_dir)? {
                fs::remove_file(file?.path())?;
            }
            let sessions = tx.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
            for table in SESSION_TABLES {
                tx.execute(&format!("DELETE FROM {table}"), [])?;
            }
            Ok(sessions)
        })
    }

    /// `delete` removes files before rows: if a file can't be deleted, its rows stay, so the purge can
    /// run again. No session can register until it is done.
    fn purge<T>(&self, delete: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>) -> Result<T, StoreError> {
        let mut conn = open_conn(&self.registry_path)?;
        // Without this, SQLite leaves the text of deleted rows in the file.
        conn.pragma_update(None, "secure_delete", true)?;
        let tx = begin_write(&mut conn)?;
        let deleted = delete(&tx)?;
        tx.commit()?;
        Ok(deleted)
    }
}

/// The tables with rows about one session, by its `canonical_id`.
const SESSION_TABLES: [&str; 3] = ["sessions", "call_bindings", "workspace_snapshots"];

/// Every row about a session comes with this one, which `purge` and `ctxctl inspect` find it by. It
/// leaves a known session's transcript alone, because the archive's offsets are into that file.
fn register_session(
    tx: &Transaction<'_>,
    key: &SessionKey,
    transcript_path: &Path,
    clock: &dyn Clock,
) -> Result<(), StoreError> {
    let canonical_id = key.canonical_id();
    tx.execute(
        "INSERT INTO sessions (canonical_id, harness, session_key_json, db_file, transcript_path, started_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT(canonical_id) DO UPDATE SET last_seen_at = excluded.last_seen_at",
        params![
            canonical_id,
            key.harness().as_str(),
            serde_json::to_string(key)?,
            ArchiveStore::session_db_name(&canonical_id),
            transcript_path.to_string_lossy(),
            clock.now_unix_secs()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    use ctxctl_domain::SearchMode;

    use crate::testing::{FixedClock, ingested, prompt_row, query, search};

    #[test]
    fn a_session_gets_back_its_own_latest_workspace_snapshot() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        for (session, branch, taken_at) in [("a", "first", 100), ("a", "second", 200), ("b", "other", 300)] {
            store
                .record_workspace_snapshot(
                    &agy(session),
                    Path::new("a.jsonl"),
                    &on_branch(branch),
                    &FixedClock(taken_at),
                )
                .unwrap();
        }
        let latest = |session| store.latest_workspace_snapshot(&agy(session)).unwrap();
        assert_eq!(latest("a"), Some(on_branch("second")));
        assert_eq!(latest("c"), None);
    }

    #[test]
    fn a_snapshot_that_0_1_14_stored_still_reads() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let key = agy("a");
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

    fn agy(id: &str) -> SessionKey {
        SessionKey::Agy {
            conversation_id: id.into(),
        }
    }

    fn on_branch(branch: &str) -> WorkspaceSnapshot {
        WorkspaceSnapshot::Clean {
            branch: Some(branch.into()),
            head: "abc1234".into(),
        }
    }

    fn rows(store: &ArchiveStore, table: &str) -> u64 {
        open_conn(&store.registry_path)
            .unwrap()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_purge_that_fails_to_delete_the_archive_can_run_again() {
        let tmp = TempDir::new().unwrap();
        for purge in [
            |store: &ArchiveStore| store.purge_session("agy:session").map(usize::from),
            ArchiveStore::purge_all,
        ] {
            let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
            store
                .record_call_binding("toolu_1", &key, Path::new("a.jsonl"), &FixedClock(100))
                .unwrap();
            store
                .record_workspace_snapshot(&key, Path::new("a.jsonl"), &on_branch("main"), &FixedClock(100))
                .unwrap();
            let db_path = store.session_db_path(&store.get_session(&key).unwrap().unwrap().db_file);

            // A file can't be unlinked by a name that a directory has.
            let archive = fs::read(&db_path).unwrap();
            fs::remove_file(&db_path).unwrap();
            fs::create_dir(&db_path).unwrap();
            purge(&store).unwrap_err();
            assert!(store.get_session(&key).unwrap().is_some());

            fs::remove_dir(&db_path).unwrap();
            fs::write(&db_path, archive).unwrap();
            assert_eq!(purge(&store).unwrap(), 1);
            assert!(!db_path.exists());
            for table in SESSION_TABLES {
                assert_eq!(rows(&store, table), 0, "{table}");
            }
            assert_eq!(purge(&store).unwrap(), 0);
        }
    }

    #[test]
    fn a_purge_covers_every_table_of_the_registry() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let conn = open_conn(&store.registry_path).unwrap();
        let mut tables = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
            .unwrap();
        let tables: BTreeSet<String> = tables
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(tables, SESSION_TABLES.map(str::to_string).into());
    }

    #[test]
    fn a_purge_finds_what_an_unregistered_session_left() {
        let tmp = TempDir::new().unwrap();
        for purge in [
            |store: &ArchiveStore| store.purge_session("agy:session").map(drop),
            |store: &ArchiveStore| store.purge_all().map(drop),
        ] {
            let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
            store
                .record_workspace_snapshot(&key, Path::new("a.jsonl"), &on_branch("main"), &FixedClock(100))
                .unwrap();
            open_conn(&store.registry_path)
                .unwrap()
                .execute("DELETE FROM sessions", [])
                .unwrap();

            purge(&store).unwrap();
            assert_eq!(rows(&store, "workspace_snapshots"), 0);
            assert_eq!(fs::read_dir(&store.sessions_dir).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_purged_session_is_not_left_in_the_registry_s_file() {
        let tmp = TempDir::new().unwrap();
        for purge in [
            |store: &ArchiveStore| store.purge_session("agy:session").map(drop),
            |store: &ArchiveStore| store.purge_all().map(drop),
        ] {
            let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
            store
                .record_workspace_snapshot(&key, Path::new("a.jsonl"), &on_branch("secret-plan"), &FixedClock(100))
                .unwrap();
            let mentioned = || {
                let bytes = fs::read(&store.registry_path).unwrap();
                String::from_utf8_lossy(&bytes).contains("secret-plan")
            };
            assert!(mentioned());
            purge(&store).unwrap();
            assert!(!mentioned());
        }
    }

    #[test]
    fn a_session_known_only_by_its_workspace_is_purged_by_age() {
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        store
            .record_workspace_snapshot(&agy("a"), Path::new("a.jsonl"), &on_branch("main"), &FixedClock(100))
            .unwrap();
        assert_eq!(store.purge_older_than(1, &FixedClock(100 + 86_400)).unwrap(), 1);
        assert_eq!(store.latest_workspace_snapshot(&agy("a")).unwrap(), None);
    }

    #[test]
    fn only_an_ingest_that_worked_changes_which_transcript_an_archive_reads() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        let elsewhere = tmp.path().join("elsewhere.jsonl");
        let hits = || search(&store, &key, &query("hello", SearchMode::Fts)).len();

        store.ingest_session(&key, &elsewhere, &FixedClock(200)).unwrap_err();
        assert_eq!(hits(), 1);
        store
            .record_call_binding("toolu_1", &key, &elsewhere, &FixedClock(200))
            .unwrap();
        store
            .record_workspace_snapshot(&key, &elsewhere, &on_branch("main"), &FixedClock(200))
            .unwrap();
        assert_eq!(hits(), 1);

        fs::write(&elsewhere, prompt_row("hello again")).unwrap();
        store.ingest_session(&key, &elsewhere, &FixedClock(200)).unwrap();
        assert_eq!(store.get_session(&key).unwrap().unwrap().transcript_path, elsewhere);
        assert_eq!(hits(), 1);
    }

    #[test]
    fn purging_by_age_keeps_the_sessions_seen_since() {
        const DAY: u64 = 86_400;
        let tmp = TempDir::new().unwrap();
        let store = ArchiveStore::open(tmp.path().join("state")).unwrap();
        let transcript = tmp.path().join("session.jsonl");
        fs::write(&transcript, prompt_row("hello")).unwrap();
        for day in [10, 20, 25] {
            let key = agy(&format!("day-{day}"));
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
