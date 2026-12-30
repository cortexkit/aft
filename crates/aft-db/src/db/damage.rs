//! What this process knows about a damaged `aft.db`.
//!
//! SQLite reports a damaged file at the moment it reads the damaged part, which
//! can be the first page at the start or a page that nobody needed for weeks.
//! From then on this process leaves the file alone: it doesn't open it again,
//! doesn't write to it, and never puts a new database in its place. The person
//! still has the file, and can decide what to do with it. The next start looks
//! at it again.

use std::collections::BTreeMap;
use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use rusqlite::ErrorCode;

use super::{SqliteStore, TrackedConnection};

/// For a person, in the module's health answer.
pub const SUMMARY: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Run `ck doctor`.";
/// For the caller of a tool that needs the database.
pub const REFUSAL: &str = "Agent Foundational Toolkit's database is damaged, so it can't edit files or run commands. Reading and searching still work. Run `ck doctor`.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damage {
    pub path: PathBuf,
    /// SQLite's own words.
    pub error: String,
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

/// Remember that the file is damaged. Only the first call for a file logs.
pub fn record(path: &Path, error: &str) -> Arc<Damage> {
    let mut found = FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(damage) = found.get(&key(path)) {
        return Arc::clone(damage);
    }
    let damage = Arc::new(Damage {
        path: path.to_path_buf(),
        error: error.to_owned(),
    });
    found.insert(key(path), Arc::clone(&damage));
    ANY.store(true, Ordering::Release);
    drop(found);
    tracing::error!(
        path = %damage.path.display(), error = %damage.error,
        "the database is damaged; edits and commands are refused until the next start, and the file is left as it is"
    );
    damage
}

/// The damage this process has found in the file at `path`. Touches the file
/// system only after some database was found damaged.
pub fn recorded(path: &Path) -> Option<Arc<Damage>> {
    if !ANY.load(Ordering::Acquire) {
        return None;
    }
    FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key(path))
        .cloned()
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
/// changing it. `None` means that none was found within `limit`, which for a
/// large file doesn't prove that there is none.
pub fn inspect(path: &Path, limit: Duration) -> Option<String> {
    if !std::fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() > 0) {
        return None;
    }
    let conn = TrackedConnection::open_path_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{open, DbMutex, OpenError};

    /// Overwrite the root page of `object` with rubbish.
    fn damage(path: &Path, object: &str) {
        let conn = open(path).unwrap();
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

    #[test]
    fn a_damaged_page_met_by_an_ignored_error_stops_the_connection_and_logs_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        damage(&path, "backups");
        let before = std::fs::read(&path).unwrap();
        let db = DbMutex::new(open(&path).unwrap());
        assert!(recorded(&path).is_none() && !db.is_damaged());
        let ((), lines) = crate::logging::capture_log_lines(|| {
            for _ in 0..3 {
                let conn = db.lock().unwrap();
                let tx = conn.unchecked_transaction().unwrap();
                let _ = tx.execute("DELETE FROM backups WHERE id=1", []);
                drop(tx);
            }
        });
        assert!(db.is_damaged());
        assert_eq!(
            recorded(&path).unwrap().path,
            std::fs::canonicalize(&path).unwrap()
        );
        let named = lines
            .iter()
            .filter(|line| line.contains("the database is damaged"))
            .count();
        assert_eq!(named, 1, "{lines:?}");
        let write = db
            .lock()
            .unwrap()
            .execute("INSERT INTO host_state VALUES ('later','1',0)", []);
        assert!(write.is_err(), "a damaged database took a write");
        assert!(matches!(open(&path), Err(OpenError::Damaged(_))));
        drop(db);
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
        let limit = Duration::from_secs(30);
        assert!(inspect(&path, limit).is_none(), "no file");
        std::fs::write(&path, b"").unwrap();
        assert!(inspect(&path, limit).is_none(), "empty file");
        drop(open(&path).unwrap());
        assert_eq!(inspect(&path, limit), None, "sound file");
        damage(&path, "idx_bash_tasks_terminal_retention");
        let before = std::fs::read(&path).unwrap();
        assert!(inspect(&path, limit).is_some());
        assert!(
            recorded(&path).is_none(),
            "looking must not refuse the file"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}
