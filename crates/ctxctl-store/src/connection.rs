//! Opens SQLite files that only their owner can read, and removes them.

use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::StoreError;

/// How long a connection waits for a lock that another process holds.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn open_conn(path: &Path) -> Result<Connection, StoreError> {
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

/// Locks the file before the first read, so what the transaction reads stays true until it commits.
pub(crate) fn begin_write(conn: &mut Connection) -> Result<Transaction<'_>, StoreError> {
    #[expect(clippy::disallowed_methods, reason = "this is `begin_write`")]
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    Ok(tx)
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

pub(crate) fn ensure_dir_0700(dir: &Path) -> Result<(), StoreError> {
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

/// Returns whether there was a file to delete.
pub(crate) fn unlink_sqlite_files(db_path: &Path) -> Result<bool, StoreError> {
    let mut found = false;
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db_path.to_string_lossy()));
        if p.exists() {
            fs::remove_file(&p)?;
            found = true;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use tempfile::TempDir;

    use crate::ArchiveStore;
    use crate::testing::{ingested, prompt_row};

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
    fn a_lock_that_another_process_keeps_is_reported_as_busy() {
        let tmp = TempDir::new().unwrap();
        let (store, _) = ingested(&tmp, "session", &prompt_row("hello"));
        let mut holder = open_conn(&store.registry_path).unwrap();
        let held = begin_write(&mut holder).unwrap();
        let mut waiting = open_conn(&store.registry_path).unwrap();
        waiting.busy_timeout(Duration::ZERO).unwrap();
        assert!(matches!(begin_write(&mut waiting), Err(StoreError::Busy)));
        drop(held);
        begin_write(&mut waiting).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_its_owner_can_open_the_archive() {
        let tmp = TempDir::new().unwrap();
        let (store, key) = ingested(&tmp, "session", &prompt_row("hello"));
        let record = store.get_session(&key).unwrap().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        assert_eq!(mode(&tmp.path().join("session")), 0o700);
        assert_eq!(mode(&store.sessions_dir), 0o700);
        assert_eq!(mode(&store.registry_path), 0o600);
        assert_eq!(mode(&store.session_db_path(&record.db_file)), 0o600);
    }
}
