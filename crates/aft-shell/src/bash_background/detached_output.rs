use super::persistence::{
    create_control_file, open_control_file, resolve_task_layout, PersistedTask, TaskLayout,
    TaskPaths,
};
use crate::local_secret::output_reader::{self, ReaderStatus};
use crate::local_secret::scrub::{PipeDrain, Sessions};
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

const LOCK_FILE: &str = "output-reader";

pub(super) fn create(paths: &TaskPaths) -> io::Result<(File, File)> {
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
    if task.paths.layout != TaskLayout::Directory {
        return Err(io::Error::other(
            "the task has no private control directory",
        ));
    }
    let lock = create_control_file(&task.dirs, LOCK_FILE, b"")?;
    // Opening again gives us a lock probe independent of the inherited handle.
    let probe = open_control_file(&task, LOCK_FILE)?;
    Ok((lock, probe))
}

fn status(paths: &TaskPaths) -> io::Result<ReaderStatus> {
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
    output_reader::status(&open_control_file(&task, LOCK_FILE)?)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn stop_handover(task: &super::persistence::ResolvedTask) -> io::Result<()> {
    let lock = task.dirs.control.open_file(OsStr::new(LOCK_FILE), true)?;
    output_reader::request_handover_stop(&lock)
}

pub(super) fn replay_status(metadata: &mut PersistedTask, paths: &TaskPaths) -> bool {
    if !metadata.detached_output {
        return true;
    }
    let (drained, withheld) = match status(paths) {
        Ok(ReaderStatus::Active { withheld }) => {
            return {
                metadata.output_withheld |= withheld;
                false
            }
        }
        Ok(ReaderStatus::Complete { withheld }) => (true, withheld),
        Ok(ReaderStatus::Expired { withheld } | ReaderStatus::Failed { withheld }) => {
            (false, withheld)
        }
        Err(_) => (false, false),
    };
    metadata.output_incomplete |= !drained;
    metadata.output_withheld |= withheld;
    true
}

pub(super) fn poll(masks: &Sessions, paths: &TaskPaths, grace: Duration) -> (PipeDrain, bool) {
    match status(paths) {
        Ok(ReaderStatus::Active { withheld }) => {
            let elapsed = masks.detached_drain_elapsed(&paths.task_id);
            let outcome = if elapsed >= grace + Duration::from_secs(1) {
                PipeDrain::Expired
            } else if elapsed >= grace
                && resolve_task_layout(&paths.session_dir, &paths.task_id)
                    .and_then(|task| task.dirs.control.open_file(OsStr::new(LOCK_FILE), true))
                    .and_then(|file| output_reader::request_drain_stop(&file))
                    .is_err()
            {
                PipeDrain::Failed
            } else {
                PipeDrain::Pending
            };
            (outcome, withheld)
        }
        Ok(ReaderStatus::Complete { withheld }) => (PipeDrain::Complete, withheld),
        Ok(ReaderStatus::Expired { withheld }) => (PipeDrain::Expired, withheld),
        Ok(ReaderStatus::Failed { withheld }) => (PipeDrain::Failed, withheld),
        Err(_) => (PipeDrain::Failed, false),
    }
}

#[cfg(target_os = "linux")]
pub(super) fn discard_launcher_capture(paths: &TaskPaths) -> io::Result<()> {
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
    let probe = open_control_file(&task, LOCK_FILE)?;
    let deadline = Instant::now() + Duration::from_secs(1);
    while matches!(output_reader::status(&probe)?, ReaderStatus::Active { .. }) {
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "scope launch output reader did not finish",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    task.dirs.control.remove_file(OsStr::new(LOCK_FILE))
}
