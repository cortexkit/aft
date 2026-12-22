//! Whether `aft.db` itself is older than its reader-floor entry says.
//!
//! `ck upgrade --undo` puts back the program and the database that belong
//! together, but not `reader-floor.json`, which still carries the number the
//! newer program raised it to. The database's own schema number settles the
//! disagreement: the floor only has to cover the moment between raising it and
//! writing the newer format, and a database at a readable number holds nothing
//! this build would misread.

use std::io;
use std::path::Path;

use crate::persisted_format::PersistedStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Database {
    /// No file at the database path, so there is nothing to misread.
    Missing,
    /// The schema number of an existing database this build reads.
    Schema(u32),
}

/// What this build may safely conclude about the database under
/// `storage_root`. `None` when the database is newer than this build, or when
/// its number can't be read (locked, damaged, no schema table, empty file):
/// the floor then stays the only evidence, and it says to refuse.
pub(super) fn readable(storage_root: &Path) -> Option<Database> {
    let path = storage_root.join(PersistedStore::AftDb.name());
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Database::Missing),
        Err(_) => return None,
    }
    // Holding the guard keeps other threads from opening the database between
    // this check and the end of the peek. A connection this process already
    // has must not be joined by a second descriptor, because closing that one
    // releases the first one's POSIX locks.
    let _guard = crate::live_db_files::filesystem_guard();
    if crate::live_db_files::open_connections(&path) > 0 {
        return None;
    }
    // The peek reads through SQLite, so a schema number that is still only in
    // a leftover write-ahead log counts, and it never waits for a lock.
    let version = crate::db::peek_schema_version(&path)?;
    (1..=PersistedStore::AftDb.supported())
        .contains(&version)
        .then_some(Database::Schema(version))
}
