//! A gated Unix PTY launch must start its command only on its release token,
//! never on the newline and VEOF that closing the terminal writer sends, and
//! an aborted launch must signal the child before that writer closes.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use portable_pty::ChildKiller;

use super::persistence::{create_task_layout, BgMode, ExitMarker, ResolvedTask, TaskIoHandles};
use super::pty_runtime::PtyRuntime;
use crate::sandbox_spawn::SpawnPlan;

struct DeferredLaunch {
    runtime: PtyRuntime,
    marker: PathBuf,
    layout: ResolvedTask,
    /// Fires once both the PTY reader and the waiter have finished.
    done: crossbeam_channel::Receiver<()>,
    _handles: TaskIoHandles,
    _dir: tempfile::TempDir,
}

impl DeferredLaunch {
    /// Starts `command` behind the PTY start gate, held until released.
    /// `{marker}` in the command is replaced by the marker file path.
    fn start(task_id: &str, command: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let command = command.replace("{marker}", &marker.display().to_string());
        let layout = create_task_layout(dir.path(), "session", task_id).unwrap();
        let mut handles = TaskIoHandles::create(&layout, BgMode::Pty, false).unwrap();
        let (wake_tx, done) = crossbeam_channel::unbounded();
        let mut spawned_pgid = None;
        let runtime = super::pty_process::spawn_pty_for_command(
            &super::registry::BgTaskRegistry::new(Default::default()),
            &SpawnPlan::Unsandboxed,
            task_id,
            "session",
            &command,
            super::BashShell::Bash,
            Path::new("/bin/sh"),
            &layout.paths,
            dir.path(),
            &HashMap::new(),
            24,
            80,
            wake_tx,
            &mut handles,
            &mut spawned_pgid,
            &mut false,
            &mut None,
            &mut |_| Ok(()),
            true,
            None,
        )
        .unwrap();
        assert!(
            runtime.bootstrap_release.is_some(),
            "a deferred launch must hold its start gate"
        );
        Self {
            runtime,
            marker,
            layout,
            done,
            _handles: handles,
            _dir: dir,
        }
    }

    /// Waits for the child to be reaped and its output to be read to the end.
    fn finish(&self) -> (ExitMarker, Vec<u8>) {
        self.done
            .recv_timeout(Duration::from_secs(30))
            .expect("PTY child was not reaped");
        let exit = self
            .runtime
            .coordinator
            .observed_exit
            .get()
            .cloned()
            .expect("waiter recorded no exit");
        (exit, std::fs::read(&self.layout.paths.pty).unwrap())
    }
}

#[test]
fn gate_does_not_start_the_command_when_the_terminal_writer_closes() {
    let launch = DeferredLaunch::start("bash-0000000000000a01", "printf ran > '{marker}'");
    // Close the terminal writer while the gate is waiting and nothing has
    // signalled the child. portable-pty's writer sends a newline and VEOF as
    // it drops, so the gate reads a bare line and then end of input.
    *launch
        .runtime
        .input
        .writer()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Box::new(io::sink());
    let (exit, _) = launch.finish();
    assert!(
        !launch.marker.exists(),
        "the closing writer's newline started the gated command"
    );
    assert_eq!(exit, ExitMarker::Code(125));
}

#[test]
fn gate_starts_the_command_on_its_token_and_hides_the_echo() {
    let mut launch = DeferredLaunch::start(
        "bash-0000000000000a02",
        "printf '%s' \"${AFT_PTY_LAUNCH_GATE-unset}\" > '{marker}'; printf out",
    );
    launch.runtime.release_bootstrap().unwrap();
    let (exit, output) = launch.finish();
    assert_eq!(exit, ExitMarker::Code(0));
    assert_eq!(
        std::fs::read_to_string(&launch.marker).unwrap(),
        "unset",
        "the command inherited the gate's token"
    );
    assert_eq!(
        String::from_utf8_lossy(&output),
        "out",
        "the echoed release token reached the captured output"
    );
}

struct RecordingKiller {
    inner: Box<dyn ChildKiller + Send + Sync>,
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl std::fmt::Debug for RecordingKiller {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RecordingKiller")
    }
}

impl ChildKiller for RecordingKiller {
    fn kill(&mut self) -> io::Result<()> {
        self.events.lock().unwrap().push("child signalled");
        self.inner.kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(Self {
            inner: self.inner.clone_killer(),
            events: Arc::clone(&self.events),
        })
    }
}

/// Wraps the real terminal writer and records when it is closed; the real
/// writer still sends its newline and VEOF as it drops.
struct RecordingWriter {
    inner: Option<Box<dyn Write + Send>>,
    events: Arc<Mutex<Vec<&'static str>>>,
}

impl Write for RecordingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.inner.as_mut().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.as_mut().unwrap().flush()
    }
}

impl Drop for RecordingWriter {
    fn drop(&mut self) {
        self.events.lock().unwrap().push("writer closed");
        drop(self.inner.take());
    }
}

#[test]
fn aborted_launch_signals_the_child_before_closing_the_terminal_writer() {
    let mut launch = DeferredLaunch::start("bash-0000000000000a03", "printf ran > '{marker}'");
    let events = Arc::new(Mutex::new(Vec::new()));
    launch.runtime.killer = Box::new(RecordingKiller {
        inner: launch.runtime.killer.clone_killer(),
        events: Arc::clone(&events),
    });
    {
        let mut writer = launch
            .runtime
            .input
            .writer()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let inner = std::mem::replace(&mut *writer, Box::new(io::sink()));
        *writer = Box::new(RecordingWriter {
            inner: Some(inner),
            events: Arc::clone(&events),
        });
    }
    launch.runtime.abort_bootstrap();
    assert_eq!(
        *events.lock().unwrap(),
        ["child signalled", "writer closed"],
        "the abort closed the terminal writer before signalling the child"
    );
    let (exit, _) = launch.finish();
    assert!(!launch.marker.exists(), "an aborted launch ran its command");
    assert_eq!(exit, ExitMarker::Killed);
}
