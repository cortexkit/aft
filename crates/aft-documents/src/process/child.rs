use std::cell::Cell;
use std::ffi::OsStr;
use std::io::{self, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;

use super::{media, platform, wire};

pub const ENTRY_ARG: &str = "--aft-document-reader";
pub(super) const READY: [u8; 4] = *b"AFTD";
/// Exit code of a reader that could not give up its access.
pub(super) const NOT_CONFINED: u8 = 3;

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
/// threads are started. The command line can select the reader mode, but never
/// carries anything from the file being decoded.
#[doc(hidden)]
pub fn run_entry(args: &[impl AsRef<OsStr>]) -> ExitCode {
    let (parent, media) = match args {
        [parent] => (parent, false),
        [parent, mode] if mode.as_ref() == media::MODE => (parent, true),
        _ => return ExitCode::FAILURE,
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
    if let Err(code) = enter(parent) {
        return code;
    }
    if serve(media).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Everything a reader does before the first document byte.
fn enter(parent: u32) -> Result<(), ExitCode> {
    if platform::protect_child().is_err()
        || close_inherited().is_err()
        || platform::watch_parent(parent).is_err()
    {
        return Err(ExitCode::FAILURE);
    }
    confine_self().map_err(|_| ExitCode::from(NOT_CONFINED))
}

/// Starts like a reader, then tries what a hostile document would want.
/// Success means that all of it was refused.
#[cfg(unix)]
#[doc(hidden)]
pub fn probe_confinement(parent: u32) -> ExitCode {
    if let Err(code) = enter(parent) {
        return code;
    }
    let refused = std::fs::File::open("/etc/hosts").is_err()
        && std::fs::write(std::env::temp_dir().join("aft-confined-probe"), b"x").is_err()
        && std::net::TcpListener::bind("127.0.0.1:0").is_err()
        && aft_base::process_spawn::with_spawn_lock(|held| {
            held.spawn(&mut std::process::Command::new("/bin/ls"))
        })
        .is_err();
    if refused {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn serve(media: bool) -> io::Result<()> {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = io::stdout().lock();
    output.write_all(&READY)?;
    output.flush()?;
    if media {
        return media::serve(&mut input, &mut output);
    }
    while let Some(wire::Incoming {
        request,
        bytes,
        edit,
    }) = wire::read_request(&mut input)?
    {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(scan) = request.scan {
            #[cfg(test)]
            if super::tests::fixture_scan(&bytes, scan.idle, &mut output)? {
                continue;
            }
            super::scan::draw_page(bytes, request.format, scan, request.limits)?
                .write(&mut output)?;
            continue;
        }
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
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if request.format.is_picture() {
            let answer = super::scan::picture::describe(request.format, &bytes, request.limits);
            wire::write_answer(&mut output, &answer)?;
            continue;
        }
        let answer = crate::read(request.format, &bytes, &request.limits);
        wire::write_answer(&mut output, &answer)?;
    }
    Ok(())
}

/// AFT sets close-on-exec on its descriptors, but macOS can't do that while it
/// opens a socket, so a reader started in between inherits it. macOS refuses to
/// confine a process that holds a socket. This comes before the parent watch,
/// whose queue macOS lists as a pipe.
#[cfg(all(unix, not(test)))]
pub(super) fn close_inherited() -> io::Result<()> {
    use cortexkit_sandbox::{open_files, OpenFileKind};

    for file in open_files()? {
        // macOS ends a process that closes a descriptor the system guards.
        if file.number > libc::STDERR_FILENO && file.kind != OpenFileKind::Other {
            unsafe { libc::close(file.number) };
        }
    }
    Ok(())
}

/// Give up files, the network and other programs before any document bytes
/// arrive, so that a document which takes over its parser reaches nothing.
///
/// Linux wants exactly one thread here, and its parent watch starts none. The
/// one on macOS is already running, because confinement could refuse it.
#[cfg(all(unix, not(test)))]
fn confine_self() -> io::Result<()> {
    cortexkit_sandbox::confine_self_to_open_files()
        .map(|_| ())
        .map_err(io::Error::other)
}

/// Windows limits the process from outside, in `platform::attach_job`. A unit
/// test's reader is the test program itself, which has several threads.
#[cfg(any(not(unix), test))]
fn confine_self() -> io::Result<()> {
    Ok(())
}

#[cfg(any(not(unix), test))]
pub(super) fn close_inherited() -> io::Result<()> {
    Ok(())
}
