//! The recovery journal's project-trust stream. It lives apart from the
//! SQLite streams because trust is read without a database, and older readers
//! discard records they don't recognize when compacting the permissions journal.

use crate::durability::{self, AtomicWriteDurability};
use crate::private_storage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Once;

pub const FILE_NAME: &str = "aft.db-journal-project-trust";
const REDUNDANT_LINES: usize = 64;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Untrust,
    Trust,
}

#[derive(Deserialize, Serialize)]
struct Line<T> {
    project: T,
    decision: Decision,
}

#[derive(Default)]
pub struct Replay {
    withdrawn: BTreeSet<String>,
    lines: usize,
}

impl Replay {
    pub fn read(dir: &Path) -> io::Result<Self> {
        let path = dir.join(FILE_NAME);
        match fs::read(&path) {
            Ok(bytes) => Ok(Self::parse(&bytes)),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(Self::default())
            }
            Err(error) => {
                static WARNED: Once = Once::new();
                WARNED.call_once(|| {
                    crate::slog_warn!("project trust recovery journal is unreadable")
                });
                Err(error)
            }
        }
    }

    fn parse(bytes: &[u8]) -> Self {
        let mut replay = Self::default();
        for bytes in bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            replay.lines += 1;
            // A torn or unknown record cannot lift a readable withdrawal.
            if let Ok(line) = serde_json::from_slice::<Line<String>>(bytes) {
                replay.apply(line.project, line.decision);
            }
        }
        replay
    }

    fn apply(&mut self, project: String, decision: Decision) {
        match decision {
            Decision::Untrust => {
                self.withdrawn.insert(project);
            }
            Decision::Trust => {
                self.withdrawn.remove(&project);
            }
        }
    }

    pub fn is_withdrawn(&self, project: &str) -> bool {
        self.withdrawn.contains(project)
    }

    /// Call with the trust file's cross-process write lock held continuously
    /// since `read`, so physical line order is the order of the decisions.
    pub fn record(&mut self, dir: &Path, project: &str, decision: Decision) -> io::Result<()> {
        let path = dir.join(FILE_NAME);
        self.apply(project.to_owned(), decision);
        self.lines += 1;
        if self.lines - self.withdrawn.len() >= REDUNDANT_LINES {
            // There is no cutoff for an active withdrawal: an arbitrarily old
            // backup can still contain the grant. A lift and its old records
            // can all go because the trust file remains the source of grants.
            let mut bytes = Vec::new();
            for project in &self.withdrawn {
                encode(&mut bytes, project, Decision::Untrust)?;
            }
            durability::atomic_write(&path, &bytes, AtomicWriteDurability::FileAndDirectory)?;
            self.lines = self.withdrawn.len();
        } else {
            let mut bytes = Vec::new();
            encode(&mut bytes, project, decision)?;
            let mut file = private_storage::options()
                .create(true)
                .append(true)
                .open(&path)?;
            file.write_all(&bytes)?;
            durability::sync_file(&file, &path)?;
            durability::sync_dir(dir)?;
        }
        Ok(())
    }
}

fn encode(bytes: &mut Vec<u8>, project: &str, decision: Decision) -> io::Result<()> {
    // Start with a separator so a partial last record cannot hide the next one.
    bytes.push(b'\n');
    serde_json::to_writer(bytes, &Line { project, decision })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_keeps_only_active_withdrawals_regardless_of_age() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut replay = Replay::read(dir).unwrap();
        replay.record(dir, "oldest", Decision::Untrust).unwrap();
        replay.record(dir, "lifted", Decision::Untrust).unwrap();
        replay.record(dir, "lifted", Decision::Trust).unwrap();
        // Repeated withdrawals are redundant; none of them can push out a
        // withdrawal whose matching grant could still be present in a backup.
        for _ in 0..REDUNDANT_LINES - 1 {
            replay.record(dir, "repeated", Decision::Untrust).unwrap();
        }

        let replay = Replay::read(dir).unwrap();
        assert_eq!(replay.lines, 2);
        assert!(replay.is_withdrawn("oldest"));
        assert!(replay.is_withdrawn("repeated"));
        assert!(!replay.is_withdrawn("lifted"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
