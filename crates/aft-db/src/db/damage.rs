//! What this process knows about a damaged `aft.db`.
//!
//! SQLite reports damage at the moment it reads the damaged part of the file.
//!
//! If that is while the database is opened, there is nothing to work with. This
//! process then leaves the file alone: it doesn't open it again, doesn't write
//! to it, and never puts a new database in its place. The person still has the
//! file, and can decide what to do with it. The next start looks at it again.
//!
//! A database that opened can have one bad page in a table that only
//! housekeeping reads. Everything that doesn't need the page goes on; only a
//! call that met it is refused.

use std::collections::BTreeMap;
use std::io;
use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use rusqlite::ErrorCode;

use super::{SqliteStore, TrackedConnection};

/// Health's sentence for a person when the database can't be opened.
pub const SUMMARY: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Run `ck doctor`.";
/// The answer to every call that needs a database that can't be opened.
pub const REFUSAL: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Reading and searching still work. Run `ck doctor`.";
/// Health's sentence for a person when the database opened and a part is bad.
pub const PART_SUMMARY: &str = "Part of Agent Foundational Toolkit's database is damaged. Most things work, but some edits or commands may be refused. Run `ck doctor`.";
/// The answer to a call that met the bad part.
pub const PART_REFUSAL: &str = "Agent Foundational Toolkit's database is damaged in a part that this call needs, so the call was refused. Run `ck doctor`.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damage {
    pub path: PathBuf,
    /// What AFT or SQLite found.
    pub error: String,
    /// The database is open, and only a part of it is damaged.
    pub opened: bool,
}

thread_local! {
    static MET: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

static ANY: AtomicBool = AtomicBool::new(false);
static FOUND: Mutex<BTreeMap<PathBuf, Arc<Damage>>> = Mutex::new(BTreeMap::new());

/// Whether SQLite calls the file itself damaged. A locked file, a full disk or
/// a missing permission says nothing about the contents.
pub fn is_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Remember that the file couldn't be opened because it is damaged.
pub fn record(path: &Path, error: &str) -> Arc<Damage> {
    let (damage, new) = remember(path, error, false);
    if new {
        tracing::error!(
            path = %damage.path.display(), error = %damage.error,
            "the database is damaged; edits and commands are refused until the next start, and the file is left as it is"
        );
    }
    damage
}

/// Remember that the first use of a new connection met damage, before anything
/// else could use that connection. No connection to the file is left, so this
/// replaces a finding that calls the database open.
pub(super) fn record_unpublished(path: &Path, error: &str) -> Arc<Damage> {
    FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key(path));
    record(path, error)
}

/// Remember that a statement of this thread met a damaged part of the open
/// database.
pub(super) fn met(path: Option<&Path>, error: &str) {
    let _ = MET.try_with(|met| met.set(met.get().wrapping_add(1)));
    let Some(path) = path else {
        return;
    };
    let (damage, new) = remember(path, error, true);
    if new {
        tracing::error!(
            path = %damage.path.display(), error = %damage.error,
            "a part of the database is damaged; calls that need it are refused, and everything else goes on"
        );
    }
}

/// How often this thread has met damage. A step that may ignore an error of the
/// database compares the number before and after.
pub fn met_here() -> u64 {
    MET.try_with(std::cell::Cell::get).unwrap_or(0)
}

/// The first finding for a file stays, so that a second, failing open doesn't
/// take away a connection that works. Returns whether this is the first one.
fn remember(path: &Path, error: &str, opened: bool) -> (Arc<Damage>, bool) {
    let mut found = FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = key(path);
    if let Some(damage) = found.get(&key) {
        return (Arc::clone(damage), false);
    }
    let damage = Arc::new(Damage {
        path: path.to_path_buf(),
        error: error.to_owned(),
        opened,
    });
    found.insert(key, Arc::clone(&damage));
    ANY.store(true, Ordering::Release);
    (damage, true)
}

/// The damage this process has found in the file at `path`. Touches the file
/// system only after some database was found damaged.
pub fn known(path: &Path) -> Option<Arc<Damage>> {
    if !ANY.load(Ordering::Acquire) {
        return None;
    }
    FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key(path))
        .cloned()
}

/// [`known`] damage that keeps the database from being opened.
pub fn unusable(path: &Path) -> Option<Arc<Damage>> {
    known(path).filter(|damage| !damage.opened)
}

/// Whether an error text comes from damage in the database.
pub fn told_in(message: &str) -> bool {
    [
        PART_REFUSAL,
        "database disk image is malformed",
        "file is not a database",
    ]
    .iter()
    .any(|words| message.contains(words))
}

/// Have SQLite report damage it meets in any later statement.
///
/// Hundreds of statements run on the shared connection, and many callers only
/// log or ignore an error. SQLite's error log sees each damaged page, whatever
/// the caller does with the result.
pub fn watch() {
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        // SAFETY: `on_error` runs no SQLite call; it only sets a value of its
        // own thread. SQLite allows this option to be set at any time.
        if let Err(error) = unsafe { rusqlite::trace::config_log(Some(on_error)) } {
            tracing::warn!(error = %error, "SQLite's error log is not available");
        }
    });
}

fn on_error(code: c_int, _message: &str) {
    if matches!(
        code & 0xff,
        rusqlite::ffi::SQLITE_CORRUPT | rusqlite::ffi::SQLITE_NOTADB
    ) {
        super::connection_mutex::note_damage(rusqlite::ffi::code_to_str(code & 0xff));
    }
}

/// Look for damage in a database that this process doesn't use, without
/// changing it. `source` is a path or a SQLite `file:` URI. `None` means that
/// none was found within `limit`, which for a large file doesn't prove that
/// there is none.
pub fn inspect(source: &str, limit: Duration) -> Option<String> {
    let conn = TrackedConnection::open_with_flags(
        source,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        SqliteStore::AftDb,
    );
    let checked = conn.and_then(|mut conn| {
        conn.busy_timeout(limit.min(Duration::from_secs(1)))?;
        let deadline = Instant::now() + limit;
        conn.progress_handler(10_000, Some(move || Instant::now() >= deadline))?;
        look(&conn)
    });
    match checked {
        Ok(problem) => problem,
        Err(error) => is_damage(&error).then(|| error.to_string()),
    }
}

fn look(conn: &TrackedConnection) -> rusqlite::Result<Option<String>> {
    conn.query_row("PRAGMA schema_version", [], |_| Ok(()))?;
    let tables = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND rootpage>0")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for table in tables {
        let table = table.replace('"', "\"\"");
        conn.prepare(&format!("SELECT 1 FROM \"{table}\" LIMIT 1"))?
            .exists([])?;
    }
    // Beside damaged pages this lists rows that break a constraint. Those don't
    // stop SQLite, so only a line about the page structure ("Tree 5 page 9 ...")
    // counts.
    let mut check = conn.prepare("PRAGMA quick_check(20)")?;
    let mut lines = check.query([])?;
    while let Some(line) = lines.next()? {
        let line: String = line.get(0)?;
        if let Some(at) = line.find("Tree ") {
            return Ok(line[at..].lines().next().map(str::to_owned));
        }
    }
    Ok(None)
}

/// Explain why a database and its surviving write-ahead log cannot be opened.
/// Only inspect metadata: closing a second descriptor would release SQLite's
/// POSIX locks on that file.
pub fn orphaned_wal(path: &Path) -> io::Result<Option<String>> {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    // Stat the log first. SQLite writes the main database header before it
    // can put bytes in the WAL. Checking the database first could see it missing
    // and then see the log written by a healthy concurrent first opener.
    // Windows can refuse this while another process is deleting the log, which
    // is no reason to keep a healthy database closed.
    let unknown = match std::fs::metadata(&wal) {
        Ok(file) if file.is_file() && file.len() > 0 => None,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => Some(error),
    };
    let state = match std::fs::metadata(path) {
        Ok(file) if file.is_file() && file.len() == 0 => "empty",
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => "missing",
        Err(error) => return Err(error),
    };
    if let Some(error) = unknown {
        return Err(error);
    }
    let name = path.file_name().unwrap_or(path.as_os_str());
    Ok(Some(format!(
        "{} is {state}, but its log {} still holds data",
        name.to_string_lossy(),
        wal.file_name().unwrap_or(wal.as_os_str()).to_string_lossy()
    )))
}

pub(super) fn before_open(path: &Path) -> rusqlite::Result<()> {
    let damage = match unusable(path) {
        Some(damage) => damage,
        None => match orphaned_wal(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
        {
            Some(cause) => record(path, &cause),
            None => return Ok(()),
        },
    };
    Err(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        Some(damage.error.clone()),
    ))
}

/// Overwrite the root page of a table or index with rubbish.
#[cfg(any(test, feature = "test-support"))]
pub fn overwrite_root_page_for_test(path: &Path, object: &str) {
    let conn = super::open(path).unwrap();
    let (page, size) = conn
        .query_row(
            "SELECT rootpage, (SELECT page_size FROM pragma_page_size) FROM sqlite_schema WHERE name=?1",
            [object],
            |row| Ok((row.get::<_, i64>(0)? as usize, row.get::<_, i64>(1)? as usize)),
        )
        .unwrap();
    drop(conn);
    let mut bytes = std::fs::read(path).unwrap();
    bytes[(page - 1) * size..page * size].fill(0xa7);
    std::fs::write(path, bytes).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{open, open_readonly, open_with_mode, DbMutex, OpenError, OpenMode};

    use super::overwrite_root_page_for_test as damage;

    #[test]
    fn orphaned_wal_refuses_all_open_modes_before_sqlite_opens_any_file() {
        use crate::db::lifecycle::thread_counts::total_opens_on_this_thread;

        for state in ["missing", "empty"] {
            for attempt in 0..4 {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("aft.db");
                if state == "empty" {
                    std::fs::write(&path, b"").unwrap();
                }
                let sidecars: [(_, &[u8]); 3] = [
                    (dir.path().join("aft.db-wal"), b"remaining log bytes"),
                    (dir.path().join("aft.db-shm"), b"shared memory bytes"),
                    (dir.path().join("aft.db-journal"), b"rollback journal bytes"),
                ];
                for (file, bytes) in &sidecars {
                    std::fs::write(file, bytes).unwrap();
                }

                let before = total_opens_on_this_thread(SqliteStore::AftDb);
                let (error, lines) = crate::logging::capture_log_lines(|| {
                    match attempt {
                        0 => open(&path),
                        1 => open_with_mode(&path, OpenMode::SingleAttempt),
                        2 => open_readonly(&path),
                        // The gh shim uses a writable opener without CREATE.
                        _ => super::super::gh_speech::connect(&path)
                            .map_err(OpenError::from)
                            .map_err(|error| error.recorded_at(&path)),
                    }
                    .unwrap_err()
                });
                let cause = format!("aft.db is {state}, but its log aft.db-wal still holds data");
                let OpenError::Damaged(damage) = error else {
                    panic!("expected damage: {error}");
                };
                assert_eq!(damage.error, cause);
                assert!(!damage.opened);
                assert!(
                    lines.iter().any(|line| {
                        line.contains("the database is damaged; edits and commands are refused")
                            && line.contains(&cause)
                    }),
                    "{lines:?}"
                );
                assert_eq!(total_opens_on_this_thread(SqliteStore::AftDb), before);
                assert!(matches!(open(&path), Err(OpenError::Damaged(_))));

                if state == "empty" {
                    assert_eq!(std::fs::read(&path).unwrap(), b"");
                } else {
                    assert!(!path.exists());
                }
                for (file, bytes) in sidecars {
                    assert_eq!(std::fs::read(file).unwrap(), bytes);
                }
            }
        }
    }

    #[test]
    fn orphaned_wal_check_allows_first_start_without_a_filled_log() {
        for empty_log in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("aft.db");
            if empty_log {
                std::fs::write(dir.path().join("aft.db-wal"), b"").unwrap();
            }
            assert!(open_readonly(&path).is_err());
            assert!(!path.exists());
            let conn = open(&path).unwrap();
            assert_eq!(
                super::super::current_schema_version(&conn).unwrap(),
                super::super::CURRENT_SCHEMA_VERSION
            );
            assert!(known(&path).is_none());
        }
    }

    #[test]
    fn orphaned_wal_check_does_not_apply_to_rebuildable_stores() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        std::fs::write(dir.path().join("aft.db-wal"), b"old cache log").unwrap();
        let conn = TrackedConnection::open(&path, SqliteStore::InspectScopeCache).unwrap();
        conn.execute("CREATE TABLE fixture (id INTEGER)", [])
            .unwrap();
        assert!(known(&path).is_none());
    }

    #[test]
    fn orphaned_wal_check_allows_two_concurrent_first_openers() {
        use std::{sync::Barrier, thread};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let start = Barrier::new(2);
        thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                open(&path)
            });
            start.wait();
            let second = open(&path);
            for result in [first.join().unwrap(), second] {
                let conn = result.expect("a concurrent first opener must not see damage");
                assert_eq!(
                    super::super::current_schema_version(&conn).unwrap(),
                    super::super::CURRENT_SCHEMA_VERSION
                );
            }
        });
        assert!(known(&path).is_none());
    }

    #[test]
    fn a_damaged_page_behind_an_ignored_error_is_known_and_the_rest_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        damage(&path, "backups");
        let db = DbMutex::new(open(&path).unwrap());
        assert!(known(&path).is_none());
        let before = met_here();
        let ((), lines) = crate::logging::capture_log_lines(|| {
            for _ in 0..3 {
                let conn = db.lock().unwrap();
                let tx = conn.unchecked_transaction().unwrap();
                let _ = tx.execute("DELETE FROM backups WHERE id=1", []);
                drop(tx);
            }
        });
        assert_eq!(met_here(), before + 3);
        assert!(known(&path).unwrap().opened && unusable(&path).is_none());
        let named = lines
            .iter()
            .filter(|line| line.contains("a part of the database is damaged"))
            .count();
        assert_eq!(named, 1, "{lines:?}");
        db.lock()
            .unwrap()
            .execute("INSERT INTO host_state VALUES ('later','1',0)", [])
            .unwrap();
        assert_eq!(met_here(), before + 3, "a sound table met no damage");
        assert!(open(&path).is_ok(), "the start would survive this page");
    }

    #[test]
    fn a_file_that_cannot_be_opened_is_refused_from_then_on_and_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        damage(&path, "sqlite_autoindex_host_state_1");
        let before = std::fs::read(&path).unwrap();
        for _ in 0..2 {
            assert!(matches!(open(&path), Err(OpenError::Damaged(_))));
        }
        assert!(unusable(&path).is_some());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_busy_database_is_not_a_damaged_one() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        assert!(!is_damage(&busy));
    }

    #[test]
    fn inspect_finds_damage_in_an_index_and_accepts_a_sound_or_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let look = || inspect(path.to_str().unwrap(), Duration::from_secs(30));
        assert!(look().is_none(), "no file");
        std::fs::write(&path, b"").unwrap();
        assert!(look().is_none(), "empty file");
        drop(open(&path).unwrap());
        assert_eq!(look(), None, "sound file");
        damage(&path, "idx_bash_tasks_terminal_retention");
        let before = std::fs::read(&path).unwrap();
        assert!(look().is_some());
        assert!(known(&path).is_none(), "looking must not refuse the file");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
