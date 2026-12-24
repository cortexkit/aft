//! Running the real `gh` on Windows so that it ends the way it would without
//! the shim in between.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, ExitStatus};

use crate::process_spawn::CommandExt as _;
use windows_sys::core::BOOL;
use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
};

pub(super) fn status(command: &mut Command) -> io::Result<ExitStatus> {
    leave_ctrl_c_to_the_child();
    let mut child = command.spawn_locked()?;
    let _tie = end_with_this_process(&child);
    child.wait()
}

/// A terminal sends Ctrl+C to both processes. `gh` decides what it means, and
/// the shim waits for that instead of ending first.
pub(super) fn leave_ctrl_c_to_the_child() {
    unsafe extern "system" fn handled(event: u32) -> BOOL {
        BOOL::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }
    // SAFETY: the handler has the required signature and lives as long as the
    // program. A child process does not inherit it.
    unsafe { SetConsoleCtrlHandler(Some(handled), 1) };
}

/// While the result lives, `gh` ends when the shim is killed. Programs that
/// `gh` starts, such as a browser, are not included. Failing to set this up is
/// no reason to fail the command.
pub(super) fn end_with_this_process(child: &Child) -> Option<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
    // SAFETY: the job handle is checked and owned here, `limits` has the type
    // and size that the information class names, and `child` is still open.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle::from_raw_handle(job);
        let ready = SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) != 0
            && AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) != 0;
        ready.then_some(job)
    }
}
