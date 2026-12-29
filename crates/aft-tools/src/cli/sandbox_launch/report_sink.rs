//! Where the launcher's report lines go. They describe the sandbox, not the
//! command, so once the sandbox applies they go to the file AFT named with
//! `--report-file`. A launch that is refused prints them where the command
//! would have written, next to the refusal. So does a launch without the
//! option, for example one that a person started.

use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

/// The lowest number for the report's descriptor. The target inherits
/// descriptors 3 and 4 if they are open, so the report must never have one of
/// them. The number stays clear of those that the shared launcher opens.
const LOWEST_DESCRIPTOR: RawFd = 64;

#[derive(Default)]
pub(super) struct ReportSink {
    file: Option<File>,
    lines: Vec<String>,
}

impl ReportSink {
    /// Open the report file and delete its name, so that the target can't find
    /// it. The descriptor closes when the target starts.
    pub(super) fn open(path: Option<&Path>) -> Self {
        Self {
            file: path.and_then(|path| {
                let opened = std::fs::OpenOptions::new()
                    .append(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(path)
                    .ok()?;
                let file = move_up(&opened)?;
                let metadata = file.metadata().ok()?;
                std::fs::remove_file(path).ok()?;
                (metadata.is_file() && metadata.nlink() == 1).then_some(file)
            }),
            lines: Vec::new(),
        }
    }

    /// The report descriptor that the outer launcher passed through bubblewrap.
    /// The caller makes sure that it closes when the target starts.
    #[cfg(target_os = "linux")]
    pub(super) fn inherited(fd: Option<RawFd>) -> Self {
        Self {
            // SAFETY: the descriptor is open, and the outer launcher opened it
            // for this process alone.
            file: fd.map(|fd| unsafe { File::from_raw_fd(fd) }),
            lines: Vec::new(),
        }
    }

    pub(super) fn descriptor(&self) -> Option<RawFd> {
        self.file.as_ref().map(File::as_raw_fd)
    }

    pub(super) fn add(&mut self, line: String) {
        self.lines.push(line);
    }

    /// The sandbox applies and the target starts next.
    pub(super) fn publish(&mut self) {
        if self.lines.is_empty() {
            return;
        }
        let text = self.lines.join("\n") + "\n";
        let written = self
            .file
            .as_mut()
            .is_some_and(|file| file.write_all(text.as_bytes()).is_ok());
        if written {
            self.lines.clear();
        } else {
            self.print();
        }
    }

    /// The launch was refused.
    pub(super) fn print(&mut self) {
        for line in self.lines.drain(..) {
            eprintln!("{line}");
        }
    }

    #[cfg(test)]
    pub(super) fn lines(&self) -> &[String] {
        &self.lines
    }
}

fn move_up(file: &File) -> Option<File> {
    // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor that nothing else owns.
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, LOWEST_DESCRIPTOR) };
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

/// A free descriptor number for the copy that the launcher inside bubblewrap
/// gets. Nothing holds it until [`pass_to_inner`].
#[cfg(target_os = "linux")]
pub(super) fn inner_number(sink: &ReportSink) -> Option<RawFd> {
    move_up(sink.file.as_ref()?).map(|file| file.as_raw_fd())
}

/// Give the program that this process starts next a copy of the report's
/// descriptor. Only bubblewrap may be started after this: it passes the
/// descriptor to the launcher inside, which closes it
/// when the target starts.
#[cfg(target_os = "linux")]
pub(super) fn pass_to_inner(from: RawFd, to: RawFd) -> bool {
    // SAFETY: F_GETFD only inspects the descriptor table, and dup2 fills a
    // number that was just found to be free.
    unsafe { libc::fcntl(to, libc::F_GETFD) < 0 && libc::dup2(from, to) == to }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn the_next_program_gets_the_report_under_the_promised_number() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report");
        std::fs::write(&path, "").unwrap();
        let held = File::open(&path).unwrap();
        let sink = ReportSink::open(Some(&path));
        assert!(!path.exists());
        let from = sink.descriptor().unwrap();
        let write = |fd: RawFd| {
            std::process::Command::new("/bin/bash")
                .args(["-c", &format!("printf inner >&{fd}")])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        // Other tests of this process open and close files at the same time, so
        // one of them can take the free number first. Then ask for the next.
        let to = (0..100)
            .find_map(|_| {
                let to = inner_number(&sink).unwrap();
                assert!(from >= LOWEST_DESCRIPTOR && to >= LOWEST_DESCRIPTOR && to != from);
                assert!(!write(to), "nothing was passed yet");
                pass_to_inner(from, to).then_some(to)
            })
            .expect("a free number was never left alone");
        assert!(!pass_to_inner(from, to), "the number is taken now");
        assert!(!write(from), "the launcher's own descriptor must close");
        assert!(write(to));
        assert_eq!(std::io::read_to_string(held).unwrap(), "inner");
        // SAFETY: this test made the copy and nothing else uses it.
        unsafe { libc::close(to) };
    }
}
