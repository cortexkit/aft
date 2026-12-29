use super::{delete_pinned_task_tombstone, validate_task_id, PinnedDir, TASK_TOMBSTONE_PREFIX};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

const TOMBSTONE_LISTING_ENTRIES: usize = 10_000;

fn tombstone_parts(name: &OsStr) -> Option<(&str, &str)> {
    let name = name.to_str()?.strip_prefix(TASK_TOMBSTONE_PREFIX)?;
    let (id, suffix) = name.get(..21).zip(name.get(21..)?.strip_prefix('-'))?;
    validate_task_id(id).ok()?;
    Some((id, suffix))
}

pub(in crate::bash_background) fn task_tombstone_id(name: &OsStr) -> Option<&str> {
    let (id, suffix) = tombstone_parts(name)?;
    let hex = suffix.strip_prefix(".aft-tmp-")?;
    (hex.len() == 32
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(id)
}

pub(in crate::bash_background) fn recover_task_tombstones(
    session_path: &Path,
    names: &[OsString],
    now: SystemTime,
    grace: Duration,
    deadline: Instant,
    can_remove: impl Fn(&str) -> bool,
) -> io::Result<usize> {
    recover_bounded(
        session_path,
        names,
        now,
        grace,
        || Instant::now() >= deadline,
        TOMBSTONE_LISTING_ENTRIES,
        can_remove,
    )
}

fn recover_bounded(
    session_path: &Path,
    names: &[OsString],
    now: SystemTime,
    grace: Duration,
    expired: impl Fn() -> bool,
    entry_limit: usize,
    can_remove: impl Fn(&str) -> bool,
) -> io::Result<usize> {
    if expired() {
        return Ok(0);
    }
    let session = match PinnedDir::open(session_path) {
        Ok(session) => session,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut candidates = Vec::new();
    let mut counts = HashMap::new();
    for name in names {
        if expired() {
            return Ok(0);
        }
        let Some(id) = task_tombstone_id(name).filter(|id| can_remove(id)) else {
            continue;
        };
        let task = match session.open_dir_at(name) {
            Ok(task) => task,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let stat = task.file.metadata()?;
        // A rename changes the directory's metadata-change time even if its
        // modification time is old. A fresh rename may still be in use.
        let ctime = u64::try_from(stat.ctime()).ok().and_then(|secs| {
            let nanos = u32::try_from(stat.ctime_nsec()).ok()?;
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
        });
        let old_enough = |time| now.duration_since(time).is_ok_and(|age| age >= grace);
        if ctime.is_some_and(old_enough) && old_enough(stat.modified()?) {
            candidates.push((id, name, task));
            counts.insert(id, 0usize);
        }
    }
    if candidates.is_empty() {
        return Ok(0);
    }

    let stat = session.file.metadata()?;
    let mut entries = session.unix_entries()?;
    for _ in 0..entry_limit {
        if expired() {
            return Ok(0);
        }
        let Some(entry) = entries.next() else {
            // Do not act on a listing that raced a rename or was only partly read.
            let after = session.file.metadata()?;
            if expired() || after.ctime() != stat.ctime() || after.ctime_nsec() != stat.ctime_nsec()
            {
                return Ok(0);
            }
            let mut removed = 0;
            for (id, name, task) in candidates {
                if expired() {
                    break;
                }
                if counts[id] == 1 && can_remove(id) {
                    if !session.same_identity(&PinnedDir::open(session_path)?)? {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "pinned directory path identity changed",
                        ));
                    }
                    delete_pinned_task_tombstone(&session, name, &task, id)?;
                    removed += 1;
                }
            }
            return Ok(removed);
        };
        let (name, _) = entry?;
        // A retry for a specific task refuses to choose between entries with
        // the same task prefix, even if one has a malformed suffix.
        if let Some((id, _)) = tombstone_parts(&name) {
            if let Some(count) = counts.get_mut(id) {
                *count += 1;
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tombstone(session: &Path) -> (OsString, std::path::PathBuf) {
        let name = OsString::from(
            ".aft-task-delete-bash-0000000000000001-.aft-tmp-0123456789abcdef0123456789abcdef",
        );
        let path = session.join(&name);
        fs::create_dir(&path).unwrap();
        (name, path)
    }

    #[test]
    fn incomplete_duplicate_listing_preserves_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let (name, path) = tombstone(dir.path());
        fs::write(dir.path().join("another-entry"), "").unwrap();
        let recover = |limit, expired| {
            recover_bounded(
                dir.path(),
                std::slice::from_ref(&name),
                SystemTime::now(),
                Duration::ZERO,
                expired,
                limit,
                |_| true,
            )
            .unwrap()
        };
        assert_eq!(recover(1, || false), 0);
        assert!(path.is_dir());
        assert_eq!(recover(8, || false), 1);
        assert!(!path.exists());
    }

    #[test]
    fn duplicate_check_refuses_even_a_tombstone_with_a_malformed_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let (name, path) = tombstone(dir.path());
        let unrelated = dir
            .path()
            .join(".aft-task-delete-bash-0000000000000001-unrelated");
        fs::create_dir(&unrelated).unwrap();
        assert!(task_tombstone_id(unrelated.file_name().unwrap()).is_none());
        assert_eq!(
            recover_bounded(
                dir.path(),
                &[name],
                SystemTime::now(),
                Duration::ZERO,
                || false,
                8,
                |_| true
            )
            .unwrap(),
            0
        );
        assert!(path.is_dir() && unrelated.is_dir());
    }
}
