//! The sandbox launcher's report about a launch: the backend it used and the
//! restrictions it can't enforce. It goes to AFT's log, never into the
//! command's output.
//!
//! The launcher runs as a process of its own whose stderr is the command's
//! stderr, so it needs another way to reach AFT. AFT creates an empty file in
//! the task's private folder, keeps it open, and names it in the launcher's
//! arguments. The launcher opens the file, deletes its name, and closes its
//! descriptor when it starts the command. The command therefore finds neither a
//! path nor a descriptor, and only AFT can read what was written.

use crate::bash_background::sandbox_refusal::Enforced;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Reports are a few hundred bytes, but they list configured paths.
const MAX_REPORT_BYTES: usize = 64 * 1024;
/// How many different lines are remembered, so that each is logged once.
const REMEMBERED_LINES: usize = 128;
/// Reports of finished or running tools that nobody holds.
const MAX_UNCLAIMED: usize = 16;
/// Setting up a sandbox takes far less. A launcher with nothing to report
/// leaves its file empty, so an empty file alone doesn't say it is done.
const UNCLAIMED_LIFETIME: Duration = Duration::from_secs(30);

static UNCLAIMED: Mutex<VecDeque<(Instant, LaunchReport)>> = Mutex::new(VecDeque::new());

/// One launch's report. Dropping it writes the report to AFT's log.
#[derive(Debug)]
pub struct LaunchReport {
    path: PathBuf,
    file: File,
}

impl LaunchReport {
    /// `None` when the file can't be created. The launcher then gets no file
    /// and writes its report where the command writes.
    pub(crate) fn create(folder: &Path) -> Option<Self> {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).ok()?;
        let name: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = folder.join(format!(".launch-report-{name}"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .ok()?;
        Some(Self { path, file })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// What the launcher could do, unknown until it has reported.
    pub(crate) fn enforced(&self) -> Enforced {
        let text = self.text();
        if text.is_empty() {
            return Enforced::default();
        }
        let mut enforced = Enforced {
            mounts: Some(false),
            open_reads: Vec::new(),
            makes_connections: text
                .lines()
                .any(|line| line == "sandbox-launch: local_sockets=served"),
        };
        for (head, rest) in text
            .lines()
            .filter_map(|line| line.strip_prefix("sandbox-launch: profile="))
            .filter_map(|rest| rest.split_once(" unenforced=["))
        {
            if head.contains(" backend=bwrap") {
                enforced.mounts = Some(true);
            }
            let entries = rest.split(']').next().unwrap_or(rest);
            // An entry with `*` is about files made after the launch. Those
            // that exist when the command starts are closed one by one.
            enforced.open_reads.extend(
                entries
                    .split(',')
                    .filter_map(|entry| entry.strip_prefix("read:"))
                    .filter(|path| !path.ends_with('*'))
                    .map(str::to_owned),
            );
        }
        enforced
    }

    /// Keep the report of a tool whose caller has no place for it. It is logged
    /// at the next launch after the launcher wrote it.
    pub(crate) fn log_later(self) {
        let mut done = Vec::new();
        {
            let mut unclaimed = UNCLAIMED.lock().unwrap_or_else(PoisonError::into_inner);
            let mut waiting = VecDeque::with_capacity(unclaimed.len() + 1);
            for (since, report) in unclaimed.drain(..) {
                if report.finished(since) {
                    done.push(report);
                } else {
                    waiting.push_back((since, report));
                }
            }
            waiting.push_back((Instant::now(), self));
            if waiting.len() > MAX_UNCLAIMED {
                done.extend(waiting.pop_front().map(|(_, report)| report));
            }
            *unclaimed = waiting;
        }
        // Dropping logs and closes them, outside the lock.
        drop(done);
    }

    fn finished(&self, since: Instant) -> bool {
        self.file
            .metadata()
            .map_or(true, |metadata| metadata.len() > 0)
            || since.elapsed() > UNCLAIMED_LIFETIME
    }

    fn text(&self) -> String {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 4096];
        while bytes.len() < MAX_REPORT_BYTES {
            match self.file.read_at(&mut chunk, bytes.len() as u64) {
                Ok(0) | Err(_) => break,
                Ok(read) => bytes.extend_from_slice(&chunk[..read]),
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[cfg(test)]
    pub(crate) fn write_for_test(&self, text: &str) {
        self.file.write_all_at(text.as_bytes(), 0).unwrap();
    }
}

impl Drop for LaunchReport {
    fn drop(&mut self) {
        static LOGGED: Mutex<RecentLines> = Mutex::new(RecentLines::new());
        // The launcher deletes the name first. It is still there only if the
        // launcher never started.
        if self.file.metadata().is_ok_and(|file| file.nlink() > 0) {
            let _ = std::fs::remove_file(&self.path);
        }
        #[cfg(any(test, feature = "test-support", feature = "test-hooks"))]
        for_tests::record(self);
        for line in self.text().lines() {
            let line = line.replace(char::is_control, " ");
            let new = LOGGED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_new(&line);
            if new {
                crate::slog_info!("{line}");
            }
        }
    }
}

/// The log has each different line once, so a test that needs the report of one
/// launch asks here.
#[cfg(any(test, feature = "test-support", feature = "test-hooks"))]
mod for_tests {
    use super::*;

    static REPORTS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

    pub(super) fn record(report: &LaunchReport) {
        let folder = report.path.parent().unwrap_or(Path::new("")).to_owned();
        REPORTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((folder, report.text()));
    }

    /// What the launcher reported about the launches with this temporary
    /// folder, or about all launches of this process. Waits until AFT has let
    /// go of the first report.
    pub(crate) fn reported(folder: Option<&Path>) -> String {
        let matches = |reported: Option<&Path>| folder.is_none() || reported == folder;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut unclaimed = Vec::new();
            UNCLAIMED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain_mut(|(_, report)| {
                    let wanted = matches(report.path.parent());
                    if wanted {
                        unclaimed.push(LaunchReport {
                            path: report.path.clone(),
                            file: report.file.try_clone().unwrap(),
                        });
                    }
                    !wanted
                });
            drop(unclaimed);
            let texts: Vec<String> = REPORTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(reported, _)| matches(Some(reported)))
                .map(|(_, text)| text.clone())
                .collect();
            if !texts.is_empty() {
                return texts.concat();
            }
            assert!(
                Instant::now() < deadline,
                "no sandbox launch used {folder:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}
#[cfg(any(test, feature = "test-support", feature = "test-hooks"))]
pub(crate) use for_tests::reported;

/// The lines logged most recently, as hashes.
struct RecentLines(VecDeque<blake3::Hash>);

impl RecentLines {
    const fn new() -> Self {
        Self(VecDeque::new())
    }

    /// Whether the line isn't remembered. Remembers it either way, and forgets
    /// the line that was not seen for the longest time when there are too many.
    fn is_new(&mut self, line: &str) -> bool {
        let hash = blake3::hash(line.as_bytes());
        let known = self.0.iter().position(|seen| *seen == hash);
        if let Some(index) = known {
            self.0.remove(index);
        } else if self.0.len() == REMEMBERED_LINES {
            self.0.pop_front();
        }
        self.0.push_back(hash);
        known.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_line_is_new_once_and_the_memory_is_bounded() {
        let mut lines = RecentLines::new();
        assert!(lines.is_new("common"));
        assert!(!lines.is_new("common"));
        for index in 0..REMEMBERED_LINES * 3 {
            assert!(lines.is_new(&format!("other {index}")));
            // A line that every launch repeats stays remembered.
            assert!(!lines.is_new("common"));
            assert!(lines.0.len() <= REMEMBERED_LINES);
        }
    }

    #[test]
    fn the_report_names_the_backend_and_leaves_no_file() {
        let folder = tempfile::tempdir().unwrap();
        for (text, expected) in [
            ("", None),
            (
                "sandbox-launch: signal_scope=same_command\nsandbox-launch: profile=standard backend=bwrap unenforced=[]\n",
                Some(true),
            ),
            (
                "sandbox-launch: profile=strict backend=bwrap+landlock unenforced=[a]\n",
                Some(true),
            ),
            (
                "sandbox-launch: profile=standard backend=landlock unenforced=[write:/x backend=bwrap]\n",
                Some(false),
            ),
        ] {
            let report = LaunchReport::create(folder.path()).unwrap();
            assert!(report.path().exists());
            report.write_for_test(text);
            assert_eq!(report.enforced().mounts, expected, "{text}");
            drop(report);
            assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn the_report_names_the_paths_that_stayed_readable() {
        let folder = tempfile::tempdir().unwrap();
        let report = LaunchReport::create(folder.path()).unwrap();
        report.write_for_test(
            "sandbox-launch: profile=credentials unenforced=[mask:/h/.cargo/credentials*] (bubblewrap unavailable; using direct Landlock)\n\
             sandbox-launch: profile=credentials backend=landlock unenforced=[write:/h/.npmrc,read:/h/.ssh,read:/h/.cargo/credentials*,app_launch] session_dbus_keyring_reason=x\n",
        );
        let enforced = report.enforced();
        assert_eq!(enforced.mounts, Some(false));
        assert_eq!(enforced.open_reads, ["/h/.ssh"]);
    }
}
