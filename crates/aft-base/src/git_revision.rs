//! Deadline- and output-bounded reads from git's object store.

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Output kept from git's small answers (rev-parse, ls-tree) and stderr.
pub const SMALL_OUTPUT_BYTES: usize = 64 * 1024;

/// Where a git command's standard output goes, and how much of it is allowed.
pub enum Sink {
    Memory { limit: u64 },
    File { file: std::fs::File, limit: u64 },
    Lines { limit: u64, lines: usize },
}

impl Sink {
    pub fn memory(limit: usize) -> Self {
        Self::Memory {
            limit: limit as u64,
        }
    }

    pub fn file(file: std::fs::File, limit: u64) -> Self {
        Self::File { file, limit }
    }
}

pub struct GitOutput {
    pub status: ExitStatus,
    /// Captured standard output; empty when it was written to a file.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub enum GitFailure {
    Spawn(std::io::Error),
    Timeout,
    TooLarge,
    Io(std::io::Error),
}

/// Run one read-only git command in `directory` under a deadline, killing it
/// (and anything it started) when the deadline passes or its output grows
/// past the sink's limit.
pub fn bounded_git_bytes(
    directory: &Path,
    args: &[&str],
    deadline: Instant,
    limit: usize,
) -> Option<Vec<u8>> {
    let output = run_git(directory, args, deadline, Sink::memory(limit)).ok()?;
    output.status.success().then_some(output.stdout)
}

pub fn run_git<I, S>(
    directory: &Path,
    args: I,
    deadline: Instant,
    sink: Sink,
) -> Result<GitOutput, GitFailure>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = crate::git_probe::command();
    command.arg("-C").arg(directory).args(args);
    run_bounded(&mut command, deadline, sink)
}

pub(crate) fn run_bounded(
    command: &mut Command,
    deadline: Instant,
    sink: Sink,
) -> Result<GitOutput, GitFailure> {
    command
        // Paths are file names, never patterns or pathspec magic.
        .env("GIT_LITERAL_PATHSPECS", "1")
        // Never take the index lock for an opportunistic refresh.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    supervise(command, deadline, Capture::Revision(sink))
}

enum Capture<'a> {
    Revision(Sink),
    // Identity needs the complete history and diagnostics, just like an
    // ordinary Git probe. Count starts, not successful completions.
    Identity(&'a mut usize),
}

pub(crate) fn probe_output(
    command: &mut Command,
    deadline: Instant,
    spawned: &mut usize,
) -> io::Result<Output> {
    let output = supervise(command, deadline, Capture::Identity(spawned)).map_err(probe_error)?;
    check_probe(deadline)?;
    Ok(Output {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn probe_error(error: GitFailure) -> io::Error {
    match error {
        GitFailure::Spawn(error) | GitFailure::Io(error) => error,
        GitFailure::Timeout => io::Error::new(io::ErrorKind::TimedOut, "Git probe timed out"),
        GitFailure::TooLarge => io::Error::other("Git probe output too large"),
    }
}

pub(crate) fn check_probe(deadline: Instant) -> io::Result<()> {
    remaining(deadline, true).map(|_| ()).map_err(probe_error)
}

#[cfg(all(test, unix))]
thread_local! {
    // Advance this thread's clock only once the gated Git child is running.
    static TEST_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn remaining(deadline: Instant, identity: bool) -> Result<Duration, GitFailure> {
    if identity && crate::executor::current_job_cancelled() {
        return Err(GitFailure::Io(io::Error::new(
            io::ErrorKind::Interrupted,
            "Git probe cancelled",
        )));
    }
    let now = Instant::now();
    #[cfg(all(test, unix))]
    let now = TEST_NOW.take().unwrap_or(now);
    if now >= deadline {
        return Err(GitFailure::Timeout);
    }
    Ok(deadline - now)
}

fn supervise(
    command: &mut Command,
    deadline: Instant,
    capture: Capture<'_>,
) -> Result<GitOutput, GitFailure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::process_group::isolate_in_process_group(command);
    let identity = matches!(capture, Capture::Identity(_));
    let mut child = crate::process_spawn::with_spawn_lock(|held| {
        // Setup and contention for the spawn lock consume the same budget.
        if Instant::now() >= deadline {
            return Err(GitFailure::Timeout);
        }
        held.spawn(command).map_err(GitFailure::Spawn)
    })?;
    let sink = match capture {
        Capture::Revision(sink) => sink,
        Capture::Identity(spawned) => {
            *spawned += 1;
            Sink::memory(usize::MAX)
        }
    };
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let overflow = Arc::new(AtomicBool::new(false));
    let (closed_tx, closed_rx) = mpsc::channel::<()>();

    let stdout_closed = closed_tx.clone();
    let stdout_overflow = overflow.clone();
    let stdout_thread = std::thread::spawn(move || {
        let result = copy_limited(stdout, sink, &stdout_overflow);
        let _ = stdout_closed.send(());
        result
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut captured = Vec::new();
        let limit = if identity {
            u64::MAX
        } else {
            SMALL_OUTPUT_BYTES as u64
        };
        let result = stderr.take(limit).read_to_end(&mut captured);
        let _ = closed_tx.send(());
        if identity {
            result?;
        }
        Ok(captured)
    });

    let mut open_pipes = 2u8;
    let status = loop {
        if overflow.load(Ordering::Acquire) {
            stop(&mut child);
            return Err(GitFailure::TooLarge);
        }
        if identity {
            // Report from the supervising thread, even when Git is silent.
            crate::tool_progress::report();
        }
        let wait = match remaining(deadline, identity) {
            Ok(left) => left.min(Duration::from_millis(20)),
            Err(error) => {
                stop(&mut child);
                return Err(error);
            }
        };
        if open_pipes > 0 {
            match closed_rx.recv_timeout(wait) {
                Ok(()) => open_pipes -= 1,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => open_pipes = 0,
            }
            continue;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(wait.min(Duration::from_millis(2))),
            Err(error) => {
                stop(&mut child);
                return Err(GitFailure::Io(error));
            }
        }
    };
    let stdout = stdout_thread
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("output reader panicked")))
        .map_err(GitFailure::Io)?;
    if overflow.load(Ordering::Acquire) {
        return Err(GitFailure::TooLarge);
    }
    let stderr = match stderr_thread.join() {
        Ok(result) => result.map_err(GitFailure::Io)?,
        Err(_) if identity => {
            return Err(GitFailure::Io(io::Error::other("stderr reader panicked")))
        }
        Err(_) => Vec::new(),
    };
    Ok(GitOutput {
        status,
        stdout,
        stderr,
    })
}

fn stop(child: &mut Child) {
    crate::process_group::kill_process_tree(child);
    let _ = child.wait();
}

/// Copy `reader` into the sink, stopping (and raising `overflow`) once more
/// than the sink's limit has arrived. Returns the captured bytes for a
/// memory sink.
fn copy_limited(
    mut reader: impl Read,
    sink: Sink,
    overflow: &AtomicBool,
) -> std::io::Result<Vec<u8>> {
    let (mut file, limit, mut lines) = match sink {
        Sink::Memory { limit } => (None, limit, None),
        Sink::File { file, limit } => (Some(file), limit, None),
        Sink::Lines { limit, lines } => (None, limit, Some(lines)),
    };
    let mut captured = Vec::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        total += read as u64;
        if total > limit {
            overflow.store(true, Ordering::Release);
            return Ok(captured);
        }
        if let Some(left) = &mut lines {
            let Some(remaining) =
                left.checked_sub(buffer[..read].iter().filter(|&&b| b == b'\n').count())
            else {
                overflow.store(true, Ordering::Release);
                return Ok(captured);
            };
            *left = remaining;
        }
        match file.as_mut() {
            Some(file) => file.write_all(&buffer[..read])?,
            None => captured.extend_from_slice(&buffer[..read]),
        }
    }
    if let Some(file) = file.as_mut() {
        file.flush()?;
    }
    Ok(captured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn probe_cancel_and_deadline_stop_the_tree_including_nested_unborn_steps() {
        use crate::git_probe::{
            head_commit_until, root_commits_until, with_child_env_for_test, ProbeError,
        };

        // A quiet Git wrapper with a child holding both pipes open. Only the
        // chosen step stalls. The watchdog bounds a broken test, not the proof:
        // the supervising thread advances the clock when it observes the gate.
        let script = br#"#!/bin/sh
case "$3 $4 $5" in
    'rev-parse --verify HEAD^{commit}') step=0 ;;
    'rev-list --max-parents=0 HEAD') step=1 ;;
    'rev-parse --git-dir ' ) step=2 ;;
    'rev-parse --verify --quiet') step=3 ;;
    'symbolic-ref --quiet HEAD') step=4 ;;
    'rev-parse --git-path refs/heads/main') step=5 ;;
    'rev-parse --git-path packed-refs') step=6 ;;
    *) exit 99 ;;
esac
if [ "$step" = "$STALL" ]; then
    /bin/sleep 60 &
    echo "$$ $!" > "$2/pids"
    : > "$2/ready"
    wait
    exit 98
fi
case "$step" in
    1) echo "fatal: bad revision 'HEAD'" >&2; exit 128 ;;
    2) echo .git ;;
    3) exit 1 ;;
    4) echo refs/heads/main ;;
    *) echo ".git/$5" ;;
esac
"#;
        for stall in 0..=6 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            crate::executable_cache::write_executable(&root.join("git"), script).unwrap();
            let origin = Instant::now();
            let deadline = origin + Duration::from_secs(30);
            let ready = root.join("ready");
            let token = crate::executor::JobCancellation::new();
            let (sent, progress) = mpsc::channel();
            token.set_progress(crate::tool_progress::Progress::with_clock(
                move || {
                    if ready.is_file() {
                        origin + Duration::from_secs(60)
                    } else {
                        origin
                    }
                },
                move |_| {
                    // One-shot expiry also checks that a nested timeout is
                    // propagated, not reconstructed from a later clock check.
                    if stall == 0 {
                        crate::executor::current_job_cancellation()
                            .unwrap()
                            .request_cancel();
                    } else {
                        TEST_NOW.set(Some(deadline));
                    }
                    sent.send(()).unwrap();
                    true
                },
            ));
            let _guard = crate::executor::install_job_cancellation(token);
            let mut spawned = 0;
            let error = with_child_env_for_test(
                &[
                    ("PATH", root.as_os_str()),
                    ("STALL", OsStr::new(&stall.to_string())),
                ],
                || {
                    if stall == 0 {
                        head_commit_until(root, &mut spawned, deadline)
                    } else {
                        root_commits_until(root, &mut spawned, deadline)
                    }
                },
            )
            .unwrap_err();
            progress
                .try_recv()
                .expect("live supervision reported progress");
            if stall == 0 {
                assert!(
                    matches!(error, ProbeError::Spawn(e) if e.kind() == io::ErrorKind::Interrupted)
                );
            } else {
                assert!(error.is_timeout(), "step {stall}: {error:?}");
            }
            assert_eq!(spawned, stall.max(1));
            let pids = std::fs::read_to_string(root.join("pids")).unwrap();
            let (wrapper, grandchild) = pids.trim().split_once(' ').unwrap();
            assert!(
                !crate::fs_lock::process_alive(wrapper.parse().unwrap()),
                "wrapper not reaped"
            );
            let grandchild = grandchild.parse().unwrap();
            let watchdog = Instant::now() + Duration::from_secs(5);
            while crate::fs_lock::process_alive(grandchild) {
                // Container PID 1 may leave dead grandchildren unreaped.
                #[cfg(target_os = "linux")]
                if std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                    .is_ok_and(|stat| stat.contains(") Z "))
                {
                    break;
                }
                assert!(Instant::now() < watchdog, "grandchild still running");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn memory_sink_keeps_exact_limit_and_flags_overflow() {
        let overflow = AtomicBool::new(false);
        assert_eq!(
            copy_limited(&b"abc"[..], Sink::memory(3), &overflow).unwrap(),
            b"abc"
        );
        assert!(!overflow.load(Ordering::Acquire));
        assert!(copy_limited(&b"abcd"[..], Sink::memory(3), &overflow)
            .unwrap()
            .is_empty());
        assert!(overflow.load(Ordering::Acquire));
    }

    #[test]
    fn file_sink_flushes_bytes_without_capturing_them() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("blob");
        let overflow = AtomicBool::new(false);
        let sink = Sink::file(std::fs::File::create(&path).unwrap(), 3);
        assert!(copy_limited(&b"abc"[..], sink, &overflow)
            .unwrap()
            .is_empty());
        assert_eq!(std::fs::read(path).unwrap(), b"abc");
        assert!(!overflow.load(Ordering::Acquire));
    }
}
