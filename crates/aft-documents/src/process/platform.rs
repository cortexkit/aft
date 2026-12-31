use std::io;
use std::process::Command;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
const MEMORY_BYTES: usize = 1 << 30;

#[cfg(target_os = "linux")]
pub(super) fn configure(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    let parent = unsafe { libc::getpid() };
    // The supervisor thread that forks the child stays alive while it owns
    // the reader. Linux delivers this signal when that thread (or AFT) dies.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The parent could have died between fork and prctl.
            if libc::getppid() != parent {
                return Err(io::Error::other("document reader lost its parent"));
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
pub(super) fn configure(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(super) fn configure(_: &mut Command) {}

pub(super) fn protect_child(parent: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        let limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &limits) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }

    #[cfg(target_os = "linux")]
    {
        let limit = MEMORY_BYTES as libc::rlim_t;
        let limits = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limits) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Avoid including a document in ordinary process dumps.
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }

    #[cfg(target_os = "macos")]
    {
        // stdin detects parent exit while idle. While a parser is stuck it may
        // never read again, so a separate thread watches reparenting as well.
        if unsafe { libc::getppid() } as u32 != parent {
            return Err(io::Error::other("document reader lost its parent"));
        }
        std::thread::Builder::new()
            .name("document-parent".into())
            .spawn(move || loop {
                if unsafe { libc::getppid() } as u32 != parent {
                    unsafe { libc::_exit(1) };
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            })?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = parent;
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn memory_within_limit(child: &std::process::Child) -> bool {
    // Use the physical footprint, as aft-base does for AFT itself. RSS can
    // count large clean mappings that do not cost the process physical memory.
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v4>::zeroed();
    let result = unsafe {
        libc::proc_pid_rusage(
            child.id() as libc::pid_t,
            libc::RUSAGE_INFO_V4,
            usage.as_mut_ptr().cast(),
        )
    };
    result == 0 && unsafe { usage.assume_init() }.ri_phys_footprint <= MEMORY_BYTES as u64
}

#[cfg(windows)]
pub(super) fn attach_job(
    child: &std::process::Child,
) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::*;

    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // The handle is never inherited. The child cannot start a document until
    // the supervisor has installed the Job and sends the first request.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = MEMORY_BYTES;
    if unsafe {
        SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    } == 0
        || unsafe { AssignProcessToJobObject(raw, child.as_raw_handle()) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}
