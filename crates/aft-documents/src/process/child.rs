use std::cell::Cell;
use std::ffi::OsStr;
use std::io::{self, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;

use super::{platform, wire};

pub const ENTRY_ARG: &str = "--aft-document-reader";
pub(super) const READY: [u8; 4] = *b"AFTD";

thread_local! {
    static RECOVERING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn recover_pdf<T>(read: impl FnOnce() -> T) -> Option<T> {
    let previous = RECOVERING.replace(true);
    let result = catch_unwind(AssertUnwindSafe(read));
    RECOVERING.set(previous);
    result.ok()
}

/// Dispatch from AFT's executable before any configuration, logging or worker
/// threads are started. Only the parent PID travels on the command line.
#[doc(hidden)]
pub fn run_entry(args: &[impl AsRef<OsStr>]) -> ExitCode {
    let [parent] = args else {
        return ExitCode::FAILURE;
    };
    let Some(parent) = parent.as_ref().to_str().and_then(|s| s.parse::<u32>().ok()) else {
        return ExitCode::FAILURE;
    };
    // A panic payload can contain a piece of the document. Never print it.
    // Only the PDF reader catches panics, at its own page and metadata boundaries.
    std::panic::set_hook(Box::new(|_| {
        if RECOVERING.get() {
            return;
        }
        #[cfg(unix)]
        unsafe {
            libc::_exit(1)
        };
        #[cfg(not(unix))]
        std::process::exit(1);
    }));
    if serve(parent).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn serve(parent: u32) -> io::Result<()> {
    platform::protect_child()?;
    confine_self()?;
    platform::watch_parent(parent)?;
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = io::stdout().lock();
    output.write_all(&READY)?;
    output.flush()?;
    while let Some(wire::Incoming {
        request,
        bytes,
        edit,
    }) = wire::read_request(&mut input)?
    {
        if let Some(edit) = edit {
            #[cfg(test)]
            super::tests::fixture_answer(request.format, &bytes);
            let result = crate::edit::run(request.format, bytes, edit.borrow(), &request.limits);
            wire::write_edit_answer(&mut output, &result)?;
            continue;
        }
        #[cfg(test)]
        if let Some(answer) = super::tests::fixture_answer(request.format, &bytes) {
            wire::write_answer(&mut output, &answer)?;
            continue;
        }
        let answer = crate::read(request.format, &bytes, &request.limits);
        wire::write_answer(&mut output, &answer)?;
    }
    Ok(())
}

fn confine_self() -> io::Result<()> {
    // Install confinement here while the process has one thread, before the
    // parent watcher starts and before any document bytes enter the process.
    Ok(())
}
