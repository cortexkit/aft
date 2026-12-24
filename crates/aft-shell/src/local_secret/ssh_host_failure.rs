//! Finds ssh's own line about a server it refused, in what a command printed.
//!
//! ssh stops at an unknown server before it asks AFT's agent, and its exit code is
//! the same as for other failures. So only this line tells why the login ended.

use crate::bash_background::persistence::{open_task_artifact, TaskArtifact, TaskPaths};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Mutex;

/// ssh prints this line in English on every system, and ends it with `\r\n`.
const LINE: &[u8] = b"Host key verification failed.";

/// Reads the saved output of one command. Each check reads only what is new.
pub(crate) struct HostFailure {
    paths: TaskPaths,
    progress: Mutex<Progress>,
}

#[derive(Default)]
struct Progress {
    found: bool,
    stdout: Lines,
    stderr: Lines,
}

impl HostFailure {
    pub(crate) fn in_output_of(paths: TaskPaths) -> Self {
        Self {
            paths,
            progress: Mutex::default(),
        }
    }

    /// Whether ssh printed its line while `possible` was true at some check.
    pub(crate) fn printed(&self, possible: impl FnOnce() -> bool) -> bool {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        let progress = &mut *progress;
        if !progress.found && possible() {
            let finds = |lines: &mut Lines, artifact| {
                open_task_artifact(&self.paths, artifact)
                    .and_then(|file| lines.continue_in(file))
                    .unwrap_or(false)
            };
            progress.found = finds(&mut progress.stderr, TaskArtifact::Stderr)
                || finds(&mut progress.stdout, TaskArtifact::Stdout);
        }
        progress.found
    }
}

/// How far one stream was read, and the start of its last line.
#[derive(Default)]
struct Lines {
    read: u64,
    line: Vec<u8>,
}

impl Lines {
    fn continue_in(&mut self, mut stream: impl Read + Seek) -> io::Result<bool> {
        if stream.seek(SeekFrom::End(0))? < self.read {
            // AFT cut the front of a long output.
            *self = Self::default();
        }
        stream.seek(SeekFrom::Start(self.read))?;
        let mut chunk = [0; 16 * 1024];
        loop {
            let count = stream.read(&mut chunk)?;
            self.read += count as u64;
            for byte in &chunk[..count] {
                if *byte == b'\n' {
                    if self.is_match() {
                        return Ok(true);
                    }
                    self.line.clear();
                } else if self.line.len() <= LINE.len() + 1 {
                    self.line.push(*byte);
                }
            }
            if count == 0 {
                return Ok(self.is_match());
            }
        }
    }

    fn is_match(&self) -> bool {
        self.line.strip_suffix(b"\r").unwrap_or(&self.line) == LINE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(lines: &mut Lines, text: &str) -> bool {
        lines.continue_in(io::Cursor::new(text)).unwrap()
    }

    #[test]
    fn only_the_whole_line_counts() {
        let long = "x".repeat(40_000);
        for text in [
            "Host key verification failed.",
            "Host key verification failed.\r\nfatal: Could not read from remote repository.\n",
            &format!("{long}\nHost key verification failed.\n{long}"),
        ] {
            assert!(found(&mut Lines::default(), text), "{text}");
        }
        for text in [
            "",
            "\nhost key verification failed.\n",
            "error: Host key verification failed.\n",
            "Host key verification failed. Try again.\n",
            "Host key verification failed.\r\r\n",
            &format!("{long}Host key verification failed.\n"),
        ] {
            assert!(!found(&mut Lines::default(), text), "{text}");
        }
    }

    #[test]
    fn a_growing_output_is_read_on_and_a_cut_one_again() {
        let mut lines = Lines::default();
        assert!(!found(&mut lines, "one\nHost key veri"));
        assert!(found(&mut lines, "one\nHost key verification failed.\r\n"));
        let mut lines = Lines::default();
        assert!(!found(
            &mut lines,
            "a first line that is longer than the output after the cut\n"
        ));
        assert!(found(&mut lines, "Host key verification failed."));
    }
}
