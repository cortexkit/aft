//! Removes the database rows of backup sessions whose folder is already gone.

use crate::backup::hash_session;
use crate::db::backup_rows::{self, Limits, Run};
use crate::db::DbMutex;
use std::fs;
use std::io;
use std::path::{Component, Path};
use std::time::Duration;

/// What one maintenance run may do. A run that removes this many rows holds
/// the shared connection about a hundred times, for a few milliseconds each.
const LIMITS: Limits = Limits {
    sessions: 500,
    rows: 5_000,
    time: Duration::from_secs(5),
};

/// Go on with the pass over the sessions that have rows in the `aft.db` of
/// `storage`.
pub fn run(db: &DbMutex, storage: &Path, now_ms: i64) -> Result<Run, String> {
    backup_rows::sweep(db, now_ms, LIMITS, |harness, session| {
        session_folder_is_gone(storage, harness, session)
    })
}

/// Whether the session's backup folder is confirmed gone. A folder still in
/// the layout without harnesses counts as the session's: the next edit moves
/// it. That place is checked first, so a folder that moves between the two
/// checks is found in the second one.
pub(super) fn session_folder_is_gone(storage: &Path, harness: &str, session: &str) -> bool {
    let mut parts = Path::new(harness).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return false;
    }
    let hash = hash_session(session);
    missing(storage, &storage.join("backups").join(&hash))
        && missing(storage, &storage.join(harness).join("backups").join(&hash))
}

/// Whether nothing is at `path` below `storage`, seen from the closest folder
/// above it that exists. A link to a disk that isn't connected, or a folder
/// that can't be listed, means "can't tell".
fn missing(storage: &Path, path: &Path) -> bool {
    for folder in path.ancestors() {
        match fs::symlink_metadata(folder) {
            Ok(_) => return folder != path && fs::read_dir(folder).is_ok(),
            Err(error) if error.kind() == io::ErrorKind::NotFound && folder != storage => {}
            Err(_) => return false,
        }
    }
    false
}
