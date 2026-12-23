//! A cleanup that goes through one folder's entries in many short runs.
//!
//! A folder can hold tens of thousands of entries, so a run looks at a limited
//! number of them and stops at a deadline. The open listing is kept, and the
//! next run reads on from there: starting each run from the first entry would
//! examine the same kept entries again and never reach the rest. A restart
//! begins a new pass, which has less to do because what was removed is gone.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// What a cleanup did with one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visit {
    Kept,
    Removed,
    /// Not something this cleanup decides about, so not counted.
    Skipped,
}

/// What one whole pass through a folder did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassTotals {
    pub examined: u64,
    pub removed: u64,
}

impl PassTotals {
    /// Log the finished pass: at INFO when it removed something, else DEBUG.
    pub fn log(self, what: &str) {
        let line = format!(
            "{what} pass: examined={} removed={} remaining={}",
            self.examined,
            self.removed,
            self.examined.saturating_sub(self.removed)
        );
        if self.removed > 0 {
            crate::slog_info!("{line}");
        } else {
            crate::slog_debug!("{line}");
        }
    }
}

#[derive(Debug, Default)]
pub struct FolderPass {
    entries: Option<fs::ReadDir>,
    totals: PassTotals,
}

impl FolderPass {
    /// Visit up to `limit` more entries of `folder`, or stop earlier once
    /// `budget` has passed. `visit` gets the same deadline for its own reads.
    /// Returns the totals of the whole pass when this run reached its end; the
    /// next run then starts a new pass. A missing folder is an empty pass. A
    /// folder reached through a link is refused.
    pub fn run(
        &mut self,
        folder: &Path,
        limit: usize,
        budget: Duration,
        mut visit: impl FnMut(&fs::DirEntry, Instant) -> Visit,
    ) -> io::Result<Option<PassTotals>> {
        let deadline = Instant::now() + budget;
        if self.entries.is_none() {
            self.totals = PassTotals::default();
            let kind = match fs::symlink_metadata(folder) {
                Ok(metadata) => metadata.file_type(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Some(PassTotals::default()));
                }
                Err(error) => return Err(error),
            };
            if !kind.is_dir() {
                return Err(io::Error::other("not a folder"));
            }
        }
        let entries = match &mut self.entries {
            Some(entries) => entries,
            None => self.entries.insert(fs::read_dir(folder)?),
        };
        for _ in 0..limit {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            match entries.next() {
                Some(Ok(entry)) => match visit(&entry, deadline) {
                    Visit::Kept => self.totals.examined += 1,
                    Visit::Removed => {
                        self.totals.examined += 1;
                        self.totals.removed += 1;
                    }
                    Visit::Skipped => {}
                },
                Some(Err(error)) => {
                    // The listing can't go on; the next run starts over.
                    self.entries = None;
                    return Err(error);
                }
                None => {
                    self.entries = None;
                    return Ok(Some(self.totals));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn a_pass_reads_on_where_the_last_run_stopped() {
        let folder = tempfile::tempdir().unwrap();
        for index in 0..7 {
            fs::write(folder.path().join(format!("f{index}")), "").unwrap();
        }
        let mut pass = FolderPass::default();
        let mut seen = Vec::new();
        let run = |pass: &mut FolderPass, seen: &mut Vec<String>, budget| {
            pass.run(folder.path(), 3, budget, |entry, _| {
                let name = entry.file_name().into_string().unwrap();
                seen.push(name.clone());
                match name.as_str() {
                    "f1" | "f2" => Visit::Removed,
                    "f3" => Visit::Skipped,
                    _ => Visit::Kept,
                }
            })
            .unwrap()
        };
        assert_eq!(run(&mut pass, &mut seen, LONG), None);
        assert_eq!(seen.len(), 3);
        // A run whose time is already over examines nothing.
        assert_eq!(run(&mut pass, &mut seen, Duration::ZERO), None);
        assert_eq!(seen.len(), 3);
        assert_eq!(run(&mut pass, &mut seen, LONG), None);
        assert_eq!(
            run(&mut pass, &mut seen, LONG),
            Some(PassTotals {
                examined: 6,
                removed: 2
            })
        );
        // Every entry was visited once, although no run saw them all.
        assert_eq!(seen.len(), 7);
        assert_eq!(seen.iter().collect::<BTreeSet<_>>().len(), 7);
        // The next run starts a new pass.
        assert_eq!(run(&mut pass, &mut seen, LONG), None);
        assert_eq!(seen.len(), 10);
    }

    #[test]
    fn a_missing_folder_is_an_empty_pass() {
        let folder = tempfile::tempdir().unwrap();
        let totals = FolderPass::default()
            .run(&folder.path().join("none"), 3, LONG, |_, _| Visit::Removed)
            .unwrap();
        assert_eq!(totals, Some(PassTotals::default()));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        fs::create_dir(folder.path().join("real")).unwrap();
        fs::write(folder.path().join("real/file"), "").unwrap();
        let link = folder.path().join("link");
        std::os::unix::fs::symlink(folder.path().join("real"), &link).unwrap();
        assert!(FolderPass::default()
            .run(&link, 3, LONG, |_, _| unreachable!())
            .is_err());
    }
}
