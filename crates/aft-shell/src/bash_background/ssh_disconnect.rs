//! Observes captured stderr after a confirmed SSH sign-in question.

use super::persistence::{open_task_artifact_once, TaskArtifact, TaskPaths, ValidatedArtifact};
use std::sync::{Mutex, OnceLock};

const SCAN_BYTES: u64 = 16 * 1024;

#[derive(Default)]
pub(super) struct Observation(OnceLock<Option<Mutex<Watermark>>>);

struct Watermark {
    capture: ValidatedArtifact,
    offset: u64,
    previous: Option<u8>,
}

impl Observation {
    pub(super) fn filed(&self, paths: &TaskPaths) {
        // Keep the first known position. An unavailable capture is not evidence
        // that stderr was empty. Pin the capture instead of reopening it after
        // exit, when it may have been replaced with a shortened copy.
        self.0.get_or_init(|| {
            let mut capture = open_task_artifact_once(paths, TaskArtifact::Stderr).ok()?;
            let offset = capture.len().ok()?;
            let previous = if offset == 0 {
                None
            } else {
                Some(*capture.read_range(offset - 1, 1).ok()?.first()?)
            };
            Some(Mutex::new(Watermark {
                capture,
                offset,
                previous,
            }))
        });
    }

    pub(super) fn reported(&self) -> bool {
        self.0
            .get()
            .and_then(Option::as_ref)
            .and_then(|watermark| watermark.lock().ok()?.reported())
            .unwrap_or(false)
    }
}

impl Watermark {
    fn reported(&mut self) -> Option<bool> {
        // This is a watermark in captured (and already redacted) stderr, not
        // a timestamp for when SSH wrote the line or the connection closed.
        let end = self.capture.len().ok()?;
        if end <= self.offset {
            return Some(false);
        }
        if let Some(previous) = self.previous {
            if self.capture.read_range(self.offset - 1, 1).ok()? != [previous] {
                return Some(false);
            }
        }
        let start = self.offset.max(end.saturating_sub(SCAN_BYTES));
        let read_start = start.saturating_sub(1);
        let bytes = self.capture.read_range(read_start, end - read_start).ok()?;
        if bytes.len() as u64 != end - read_start || self.capture.len().ok()? != end {
            return Some(false);
        }
        // Do not match the tail of a line crossing either the question or the
        // scan boundary. A diagnostic must also end on a captured newline.
        let lines = if start == 0 {
            &bytes
        } else if bytes[0] == b'\n' {
            &bytes[1..]
        } else if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            &bytes[newline + 1..]
        } else {
            return Some(false);
        };
        Some(lines.split_inclusive(|byte| *byte == b'\n').any(|line| {
            line.strip_suffix(b"\n")
                .is_some_and(|line| disconnect(line.strip_suffix(b"\r").unwrap_or(line)))
        }))
    }
}

fn disconnect(line: &[u8]) -> bool {
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    if matches!(
        line,
        "client_loop: send disconnect: Broken pipe"
            | "client_loop: send disconnect: Connection reset by peer"
    ) {
        return true;
    }
    if let Some(host) = line
        .strip_prefix("Connection to ")
        .and_then(|line| line.strip_suffix(" closed by remote host."))
    {
        return host_token(host);
    }
    if let Some(peer) = line
        .strip_prefix("Connection closed by ")
        .or_else(|| line.strip_prefix("Connection reset by "))
    {
        return peer_with_port(peer);
    }
    line.strip_prefix("ssh_dispatch_run_fatal: Connection to ")
        .and_then(|line| line.strip_suffix(": Connection reset by peer"))
        .is_some_and(peer_with_port)
}

fn peer_with_port(peer: &str) -> bool {
    peer.rsplit_once(" port ").is_some_and(|(host, port)| {
        host_token(host)
            && port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    })
}

fn host_token(host: &str) -> bool {
    host.bytes().any(|byte| byte.is_ascii_alphanumeric())
        && host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':' | b'%')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{allocate_task_layout, write_task_at, PersistedTask};
    use aft_net::local_secret::{approval_wait::ApprovalWaits, refusal::Program};
    use std::io::Write;
    use std::sync::Arc;

    const LINE: &str = "client_loop: send disconnect: Broken pipe\n";

    fn capture(
        before: &str,
    ) -> (
        tempfile::TempDir,
        TaskPaths,
        Arc<Observation>,
        ApprovalWaits,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let task = allocate_task_layout(directory.path(), "test").unwrap();
        let metadata = PersistedTask::starting(
            task.paths.task_id.clone(),
            "test".into(),
            "ssh example.test".into(),
            directory.path().into(),
            None,
            None,
            false,
            false,
        );
        write_task_at(&task, &metadata).unwrap();
        std::fs::write(&task.paths.stderr, before).unwrap();
        let observation = Arc::new(Observation::default());
        let waits = ApprovalWaits::observing_ssh_filings({
            let observation = observation.clone();
            let paths = task.paths.clone();
            move || observation.filed(&paths)
        });
        (directory, task.paths, observation, waits)
    }

    fn append(paths: &TaskPaths, text: &str) {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&paths.stderr)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    #[test]
    fn ssh_disconnect_needs_a_filed_ssh_question_and_a_later_stderr_line() {
        let (_dir, paths, observation, waits) = capture(LINE);
        assert!(!observation.reported());
        let _git = waits.filed(Program::Git, 100);
        append(&paths, LINE);
        assert!(!observation.reported());

        drop(waits.filed(Program::Ssh, 100));
        std::fs::write(&paths.stdout, LINE).unwrap();
        append(
            &paths,
            "Broken pipe\nfatal: Could not read from remote repository.\n",
        );
        assert!(!observation.reported());
        append(&paths, LINE);
        assert!(observation.reported());
    }

    #[test]
    fn ssh_disconnect_ignores_partial_lines_and_bounds_the_scan() {
        let (_dir, paths, observation, waits) = capture("echo: ");
        let _ssh = waits.filed(Program::Ssh, 100);
        append(&paths, LINE);
        assert!(!observation.reported());
        append(&paths, LINE.trim_end());
        assert!(!observation.reported());
        append(&paths, "\n");
        assert!(observation.reported());
        append(&paths, &"x".repeat(SCAN_BYTES as usize));
        append(&paths, LINE);
        assert!(!observation.reported());
        append(&paths, LINE);
        assert!(observation.reported());
    }

    #[test]
    fn ssh_disconnect_rejects_unavailable_truncated_and_replaced_captures() {
        let (_dir, paths, observation, waits) = capture("");
        std::fs::remove_file(&paths.stderr).unwrap();
        let _ssh = waits.filed(Program::Ssh, 100);
        std::fs::write(&paths.stderr, LINE).unwrap();
        assert!(!observation.reported());

        let (_dir, paths, observation, waits) = capture(&"x".repeat(2 * LINE.len()));
        let _ssh = waits.filed(Program::Ssh, 100);
        std::fs::write(&paths.stderr, LINE).unwrap();
        assert!(!observation.reported());

        let (_dir, paths, observation, waits) = capture("earlier output\n");
        let _ssh = waits.filed(Program::Ssh, 100);
        append(&paths, LINE);
        assert!(observation.reported());
        super::super::persistence::replace_artifact_with_tail(
            &paths,
            TaskArtifact::Stderr,
            LINE.len() as u64,
        )
        .unwrap();
        assert!(!observation.reported());
    }

    #[test]
    fn ssh_disconnect_recognizes_only_whole_diagnostics() {
        for line in [
            "Connection to example.test closed by remote host.",
            "Connection closed by 192.0.2.1 port 22",
            "Connection reset by 2001:db8::1 port 22",
            "ssh_dispatch_run_fatal: Connection to 192.0.2.1 port 22: Connection reset by peer",
        ] {
            let (_dir, paths, observation, waits) = capture("");
            let _ssh = waits.filed(Program::Ssh, 100);
            append(&paths, &format!("{line}\r\n"));
            assert!(observation.reported(), "{line}");
        }
        for line in [
            "Connection to example.test closed.",
            "Connection closed by 192.0.2.1 port 22 while reading config",
            "unrelated: Connection closed by 192.0.2.1 port 22",
            "write: Broken pipe",
            "fatal: the remote end hung up unexpectedly",
        ] {
            assert!(!disconnect(line.as_bytes()), "{line}");
        }
    }
}
