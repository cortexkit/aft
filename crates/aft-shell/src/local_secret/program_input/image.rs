use super::target::{self, Identity, Opened};
use std::ffi::{CString, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::time::Instant;

pub const ENTRY_ARG: &str = "--aft-program-input-image";

/// This is the sandbox launcher's target. It receives identity and argv, never
/// the value. Only a verified target keeps descriptor zero after this exec.
pub fn run_entry(mut args: impl Iterator<Item = OsString>) -> std::process::ExitCode {
    let result = (|| {
        let encoded = args
            .next()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let identity: Identity = serde_json::from_slice(encoded.as_bytes())?;
        let path = args
            .next()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let file = target::open(Path::new(&path))?;
        if Identity::of(&file.metadata()?) != identity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for fd in crate::sandbox_spawn::marker_fds::list_open_descriptors()? {
            if fd > 2 {
                // A launcher's control descriptors are not program inputs.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            }
        }
        let argv = std::iter::once(path)
            .chain(args)
            .map(|arg| CString::new(arg.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let env = std::env::vars_os()
            .filter(|(name, _)| {
                name.to_str().is_some_and(|name| {
                    matches!(name, "PATH" | "LC_ALL" | "TMPDIR" | "TMP" | "TEMP")
                        || super::ACCOUNT_NAMES.contains(&name)
                })
            })
            .map(|(mut name, value)| {
                name.push("=");
                name.push(value);
                CString::new(name.as_bytes())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let pointers = |strings: &[CString]| {
            strings
                .iter()
                .map(|arg| arg.as_ptr())
                .chain(std::iter::once(std::ptr::null()))
                .collect::<Vec<_>>()
        };
        exec(file, &argv[0], &pointers(&argv), &pointers(&env))
    })();
    // The parent maps any failure to the same refusal as a failed image check.
    let _: io::Result<()> = result;
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
fn exec(
    file: std::fs::File,
    _: &CString,
    argv: &[*const libc::c_char],
    env: &[*const libc::c_char],
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // Avoid a libc symbol version newer than the distributed executable's baseline.
    unsafe {
        libc::syscall(
            libc::SYS_execveat,
            file.as_raw_fd(),
            c"".as_ptr(),
            argv.as_ptr(),
            env.as_ptr(),
            libc::AT_EMPTY_PATH,
        )
    };
    Err(io::Error::last_os_error())
}

#[cfg(target_os = "macos")]
fn exec(
    _file: std::fs::File,
    path: &CString,
    argv: &[*const libc::c_char],
    env: &[*const libc::c_char],
) -> io::Result<()> {
    let mut attr = std::ptr::null_mut();
    let error = unsafe { libc::posix_spawnattr_init(&mut attr) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    let mut error = unsafe { libc::posix_spawnattr_setflags(&mut attr, 0x0040 | 0x0080) }; // SETEXEC | START_SUSPENDED
    if error == 0 {
        error = unsafe {
            crate::process_spawn::posix_spawn(
                std::ptr::null_mut(),
                path.as_ptr(),
                std::ptr::null(),
                &attr,
                argv.as_ptr().cast(),
                env.as_ptr().cast(),
            )
        };
    }
    unsafe { libc::posix_spawnattr_destroy(&mut attr) };
    Err(io::Error::from_raw_os_error(error))
}

#[cfg(target_os = "linux")]
pub(super) fn find(root: u32, target: &Opened, deadline: Instant) -> Option<u32> {
    // Walk only from the child that AFT spawned. A name match or a process in
    // the same session alone cannot prove custody of this stdin pipe.
    let mut work = vec![root];
    let mut seen = std::collections::HashSet::new();
    while let Some(pid) = work.pop() {
        if seen.len() >= 128 || Instant::now() >= deadline {
            break;
        }
        if !seen.insert(pid) {
            continue;
        }
        if std::fs::metadata(format!("/proc/{pid}/exe"))
            .is_ok_and(|meta| Identity::of(&meta) == target.identity)
        {
            return Some(pid);
        }
        let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for thread in threads.flatten() {
            if Instant::now() >= deadline {
                return None;
            }
            if let Ok(children) = std::fs::read_to_string(thread.path().join("children")) {
                work.extend(
                    children
                        .split_whitespace()
                        .filter_map(|word| word.parse::<u32>().ok()),
                );
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub(super) fn hidden_launcher(pid: u32) -> bool {
    std::fs::read_dir(format!("/proc/{pid}/task")).is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
        )
    }) && aft_base::process::child_running(pid)
        && std::fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| hides_peers(&mounts))
}

#[cfg(target_os = "linux")]
fn hides_peers(mounts: &str) -> bool {
    mounts.lines().any(|line| {
        let Some((point, options)) = line.split_once(" - proc ") else {
            return false;
        };
        point.split_whitespace().nth(4) == Some("/proc")
            && options.split_whitespace().nth(1).is_some_and(|options| {
                options.split(',').any(|option| {
                    matches!(
                        option.strip_prefix("hidepid="),
                        Some("1" | "2" | "4" | "noaccess" | "invisible" | "ptraceable")
                    )
                })
            })
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn program_input_detects_hidden_peers_on_the_proc_mount() {
    assert!(hides_peers(
        "1108 1068 0:60 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw,hidepid=invisible"
    ));
    assert!(hides_peers(
        "39 24 0:22 / /proc rw - proc proc rw,hidepid=2,gid=8"
    ));
    assert!(!hides_peers(
        "39 24 0:22 / /proc rw - proc proc rw,hidepid=off"
    ));
    assert!(!hides_peers(
        "39 24 0:22 / /other/proc rw - proc proc rw,hidepid=2"
    ));
}

#[cfg(target_os = "macos")]
#[path = "mac_image.rs"]
mod mac;
#[cfg(target_os = "macos")]
pub(super) use mac::find;
