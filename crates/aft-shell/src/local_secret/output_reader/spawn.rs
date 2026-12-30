use super::*;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub const ENTRY_ARG: &str = "--aft-output-reader";

pub(crate) struct Started {
    pub(crate) writers: [File; 2],
    pub(crate) control: Control,
    pub(crate) child: Child,
}

pub(crate) fn spawn(outputs: [File; 2], lock: File) -> io::Result<Started> {
    #[cfg(feature = "test-support")]
    if let Some(executable) = TEST_IMAGE.with(|slot| slot.borrow().clone()) {
        return spawn_at(&executable, outputs, lock);
    }
    spawn_at(&crate::pinned_executable::path()?, outputs, lock)
}

#[cfg(feature = "test-support")]
thread_local! {
    static TEST_IMAGE: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-support")]
pub fn with_test_image<T>(path: &Path, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::path::PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_IMAGE.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(TEST_IMAGE.with(|slot| slot.replace(Some(path.to_path_buf()))));
    run()
}

fn spawn_at(executable: &Path, outputs: [File; 2], lock: File) -> io::Result<Started> {
    use crate::local_secret::scrub::output_pipe;

    let (mut child, control, writers) = crate::process_spawn::with_spawn_lock(|held| {
        // macOS sets close-on-exec on the new pipe fds in a separate call.
        let (out, write_out) = output_pipe()?;
        let (err, write_err) = output_pipe()?;
        let (control, peer) = UnixDatagram::pair()?;
        let fds = [
            out.as_raw_fd(),
            err.as_raw_fd(),
            outputs[0].as_raw_fd(),
            outputs[1].as_raw_fd(),
            lock.as_raw_fd(),
            peer.as_raw_fd(),
        ];
        let mut command = Command::new(executable);
        command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_entry(&mut command, fds);
        // Only this child gets the unmasked pipe readers and mask socket.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                for fd in fds {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = held.spawn(&mut command)?;
        Ok::<_, io::Error>((child, control, [write_out, write_err]))
    })?;
    // Drop the parent's copy; the reader has the only handle that may hold
    // this lock. The completion probe opens the file separately.
    drop(lock);
    match Control::ready(control) {
        Ok(control) => Ok(Started {
            control,
            writers,
            child,
        }),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

#[cfg(not(test))]
fn configure_entry(command: &mut Command, fds: [RawFd; 6]) {
    command.arg(ENTRY_ARG).args(fds.map(|fd| fd.to_string()));
}

#[cfg(test)]
const TEST_FDS: &str = "AFT_OUTPUT_READER_TEST_FDS";

#[cfg(test)]
fn configure_entry(command: &mut Command, fds: [RawFd; 6]) {
    // The test executable has libtest's main. Re-enter one fixture in a
    // fresh process rather than forking the multithreaded test harness.
    command
        .args([
            "--exact",
            "local_secret::output_reader::spawn::entry_fixture",
        ])
        .env(TEST_FDS, fds.map(|fd| fd.to_string()).join(","));
}

#[cfg(test)]
#[test]
fn entry_fixture() -> std::process::ExitCode {
    let Ok(fds) = std::env::var(TEST_FDS) else {
        return std::process::ExitCode::SUCCESS;
    };
    let status = run_entry(fds.split(',').map(OsString::from));
    // The reader closed the harness's file descriptors along with every
    // other descriptor that wasn't part of its launch.
    std::process::exit(i32::from(status != std::process::ExitCode::SUCCESS));
}

/// Called at the executable entry before starting any other threads.
/// Only descriptor numbers travel on the command line.
#[doc(hidden)]
pub fn run_entry(args: impl Iterator<Item = OsString>) -> std::process::ExitCode {
    let result = (|| {
        let mut fds = [-1; 6];
        let mut args = args;
        for index in 0..fds.len() {
            let fd = args
                .next()
                .and_then(|arg| arg.to_str()?.parse::<RawFd>().ok())
                .filter(|&fd| fd >= 3 && !fds[..index].contains(&fd))
                .ok_or_else(|| io::Error::other("invalid output reader descriptors"))?;
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
                return Err(io::Error::last_os_error());
            }
            fds[index] = fd;
        }
        if args.next().is_some() {
            return Err(io::Error::other("unexpected output reader arguments"));
        }
        protect_process()?;
        for fd in crate::sandbox_spawn::marker_fds::list_open_descriptors()? {
            if !fds.contains(&fd) {
                unsafe { libc::close(fd) };
            }
        }
        let [out, err, out_file, err_file, lock, peer] = fds;
        // Each descriptor is open and unique, and this entry owns the process.
        unsafe {
            run(
                [File::from_raw_fd(out), File::from_raw_fd(err)],
                [File::from_raw_fd(out_file), File::from_raw_fd(err_file)],
                File::from_raw_fd(lock),
                UnixDatagram::from_raw_fd(peer),
            )
        }
    })();
    if result.is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        // Do not feed even a startup diagnostic into a command's captures.
        std::process::ExitCode::FAILURE
    }
}

fn protect_process() -> io::Result<()> {
    let limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limits) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(target_os = "macos")]
    if unsafe { libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
