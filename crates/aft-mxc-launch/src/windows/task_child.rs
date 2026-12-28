use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetExitCodeProcess, WaitForSingleObject, INFINITE,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
};

pub(super) fn main() -> i32 {
    match run(std::env::args_os().skip(2)) {
        Ok(code) => code,
        Err(error) => {
            debug(&format!("MXC task child setup failed: {error}"));
            crate::task_child_failure::UNAVAILABLE_EXIT
        }
    }
}

fn run(mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    let (Some(scratch), Some(command_line), report, None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err(io::Error::other("invalid MXC task child arguments"));
    };
    // Windows replaces TEMP and TMP when it creates the sandbox. Restore
    // them from TMPDIR only if it still names the scratch chosen by AFT.
    let path = Path::new(&scratch);
    if path.is_absolute()
        && path.file_name() == Some(OsStr::new("mxc-temp"))
        && std::env::var_os("TMPDIR").as_deref() == Some(scratch.as_os_str())
    {
        std::env::set_var("TEMP", &scratch);
        std::env::set_var("TMP", &scratch);
    } else {
        debug("MXC task scratch is unavailable; leaving the container's TEMP and TMP unchanged");
    }
    // Keep write access to the report exclusive while the shell is running.
    // The launcher already holds its separate read handle.
    let mut report = report.and_then(|path| {
        std::fs::OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .ok()
    });
    let process = spawn_line(None, &mut wide(&command_line)).inspect_err(|error| {
        // A wait error is not proof that the shell did not run.
        if let Some(file) = &mut report {
            let _ = file.write_all(&crate::task_child_failure::report(error));
        }
    })?;
    let code = wait(process);
    drop(report);
    code
}

pub(super) fn launch_line(program: Option<&OsStr>, command_line: &mut [u16]) -> io::Result<i32> {
    wait(spawn_line(program, command_line)?)
}

fn spawn_line(program: Option<&OsStr>, command_line: &mut [u16]) -> io::Result<OwnedHandle> {
    let program = program.map(wide);
    let stdin = duplicate_standard_handle(STD_INPUT_HANDLE)?;
    let stdout = duplicate_standard_handle(STD_OUTPUT_HANDLE)?;
    let stderr = duplicate_standard_handle(STD_ERROR_HANDLE)?;
    let handle = |owned: &Option<OwnedHandle>| {
        owned
            .as_ref()
            .map_or_else(null_mut, OwnedHandle::as_raw_handle)
    };
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdInput: handle(&stdin),
        hStdOutput: handle(&stdout),
        hStdError: handle(&stderr),
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // Keep the command line intact, including the selected shell's own quoting.
    // Ordinary process creation inherits this sandbox and job; do not request
    // breakaway, a different token, or any replacement sandbox attributes.
    // SAFETY: the command line is writable and NUL-terminated, and the startup
    // handles and out-parameter stay valid for this call.
    if unsafe {
        CreateProcessW(
            program
                .as_ref()
                .map_or_else(null, |program| program.as_ptr()),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            0,
            null(),
            null(),
            &startup,
            &mut process,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateProcessW returned ownership of both handles on success.
    let process_handle = unsafe { OwnedHandle::from_raw_handle(process.hProcess) };
    drop(unsafe { OwnedHandle::from_raw_handle(process.hThread) });
    Ok(process_handle)
}

fn wait(process_handle: OwnedHandle) -> io::Result<i32> {
    // SAFETY: the owned process handle remains valid throughout the wait.
    if unsafe { WaitForSingleObject(process_handle.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0;
    // SAFETY: the handle and writable exit-code buffer are valid.
    if unsafe { GetExitCodeProcess(process_handle.as_raw_handle(), &mut code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(code as i32)
}

fn duplicate_standard_handle(which: STD_HANDLE) -> io::Result<Option<OwnedHandle>> {
    // SAFETY: the selector is one of the Win32 standard handle constants.
    let original = unsafe { GetStdHandle(which) };
    if original.is_null() || original == INVALID_HANDLE_VALUE {
        return Ok(None);
    }
    let mut duplicate: HANDLE = null_mut();
    // SAFETY: duplicate the borrowed handle into our own process; we own
    // the output handle only if DuplicateHandle succeeds.
    let current = unsafe { GetCurrentProcess() };
    if unsafe {
        DuplicateHandle(
            current,
            original,
            current,
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(duplicate) }))
}

pub(super) fn debug(message: &str) {
    let message = wide(OsStr::new(message));
    // SAFETY: the message buffer is NUL-terminated and lives through the call.
    // Use the Windows debugger channel, not the command's captured stderr.
    unsafe { OutputDebugStringW(message.as_ptr()) };
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

// A unit test, not an integration test: Cargo builds the launcher itself for an
// integration test and puts it beside `aft.exe`, where every other test that
// expects a build without a launcher would find it.
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn task_child_reports_spawn_failure_but_not_shell_exit_78() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let scratch =
            Scratch(std::env::temp_dir().join(format!("aft-mxc-test-{}", std::process::id())));
        fs::create_dir(&scratch.0).unwrap();
        let report = scratch.0.join("report");
        fs::write(&report, b"").unwrap();
        let run_child = |line: String| {
            run([
                scratch.0.clone().into_os_string(),
                line.into(),
                report.clone().into_os_string(),
            ]
            .into_iter())
        };

        let missing = scratch.0.join("missing.exe");
        run_child(format!("\"{}\"", missing.display())).unwrap_err();
        assert_eq!(fs::read(&report).unwrap(), [1, 2, 0, 0, 0]);

        fs::write(&report, b"").unwrap();
        let cmd = std::env::var("ComSpec").unwrap();
        assert_eq!(
            run_child(format!("\"{cmd}\" /D /C exit 78")).unwrap(),
            crate::task_child_failure::UNAVAILABLE_EXIT
        );
        assert!(fs::read(&report).unwrap().is_empty());
    }
}
