use super::persistence::{
    create_control_file, open_control_file, resolve_task_layout, resolve_uninitialized_task_layout,
    validate_task_id, PersistedTask, TaskLayout, TaskPaths,
};
use crate::local_secret::output_reader::{self, ReaderStatus};
use crate::local_secret::scrub::{PipeDrain, Sessions};
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

const LOCK_FILE: &str = "output-reader";
// The launcher leaves this on graceful detach. Claiming it removes it, so
// another daemon cannot inherit the first replacement's mask coverage.
const RESTART_PREVIEW: &str = "restart-preview";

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

fn owns_capture(metadata: &PersistedTask) -> bool {
    metadata.detached_output
        && !metadata.session_id.is_empty()
        && metadata.mode == super::BgMode::Pipes
        && metadata.remote.is_none()
        && metadata.completion_has_non_ticket_env_secrets == Some(false)
        // The program door can approve a sudo launch whose output has a
        // separate in-process relay, so a reader's EOF is not enough there.
        && metadata.program_door_results.is_none()
}

pub(super) fn checkpoint_preview(metadata: &PersistedTask, paths: &TaskPaths) -> bool {
    owns_capture(metadata)
        && !metadata.is_terminal()
        && resolve_task_layout(&paths.session_dir, &paths.task_id)
            .and_then(|task| create_control_file(&task.dirs, RESTART_PREVIEW, b""))
            .is_ok()
}

pub(super) fn claim_preview(metadata: &PersistedTask, paths: &TaskPaths) -> bool {
    owns_capture(metadata) && remove_preview(&paths.session_dir, &paths.task_id).unwrap_or(false)
}

fn remove_preview(session_dir: &Path, task_id: &str) -> io::Result<bool> {
    let task = match resolve_uninitialized_task_layout(session_dir, task_id) {
        Ok(task) if task.paths.layout == TaskLayout::Directory => task,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match task.dirs.control.remove_file(OsStr::new(RESTART_PREVIEW)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(in crate::bash_background) fn revoke_session_previews(session_dir: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(session_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(task_id) = name.to_str().filter(|id| validate_task_id(id).is_ok()) {
            remove_preview(session_dir, task_id)?;
        }
    }
    Ok(())
}

pub(super) fn preview_is_complete(metadata: &PersistedTask, paths: &TaskPaths) -> bool {
    metadata.is_terminal()
        && owns_capture(metadata)
        && !metadata.output_incomplete
        && !metadata.output_withheld
        && matches!(
            status(paths),
            Ok(ReaderStatus::Complete { withheld: false })
        )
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
