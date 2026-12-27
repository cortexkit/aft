//! Lower CPU priority for agent commands and background indexing, so the
//! person's own apps get the processor first when the computer is busy.
//!
//! The priority is lowered before the command's first instruction, and every
//! process the command starts inherits it. Indexing lowers only its own
//! workers. A system that refuses the lower priority runs the work anyway.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

static INDEXING: AtomicBool = AtomicBool::new(false);

/// Apply the user's live setting to the next indexing work in this process.
pub fn set_indexing_requested(enabled: bool) {
    INDEXING.store(enabled, Ordering::Relaxed);
}

/// Sample the setting before choosing workers for background indexing.
pub fn indexing_requested() -> bool {
    INDEXING.load(Ordering::Relaxed)
}

/// Lower a background indexing worker. On Linux an unprivileged worker cannot
/// undo this, and new threads inherit its nice value. Call only on workers
/// dedicated to lowered work, not from threads that also run queries.
pub fn lower_indexing_thread() {
    #[cfg(target_os = "macos")]
    // SAFETY: this changes only the calling worker's QoS class.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(target_os = "linux")]
    lower_caller();
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: the pseudo-handle refers to the current thread and is always valid here.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod indexing_tests {
    use super::*;

    #[test]
    fn indexing_priority_tracks_live_setting_on_fresh_threads() {
        assert!(!indexing_requested(), "indexing defaults to normal");
        let run = || {
            std::thread::spawn(|| {
                if indexing_requested() {
                    lower_indexing_thread();
                }
                priority()
            })
            .join()
            .unwrap()
        };
        let normal = run();
        set_indexing_requested(true);
        let lowered = run();
        set_indexing_requested(false);
        #[cfg(target_os = "linux")]
        assert_eq!(lowered, NICE);
        #[cfg(target_os = "macos")]
        assert_eq!(lowered, libc::qos_class_t::QOS_CLASS_UTILITY as i32);
        // Not compared with `lowered`: a computer may run its tests at that value.
        assert_eq!(run(), normal);
    }

    #[cfg(target_os = "linux")]
    fn priority() -> i32 {
        // SAFETY: zero selects the calling thread.
        unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
    }

    #[cfg(target_os = "macos")]
    fn priority() -> i32 {
        extern "C" {
            fn pthread_get_qos_class_np(
                thread: libc::pthread_t,
                class: *mut libc::c_uint,
                relative_priority: *mut libc::c_int,
            ) -> libc::c_int;
        }
        let mut class = 0;
        let mut relative = 0;
        // SAFETY: the calling thread is live and both output pointers are writable.
        assert_eq!(
            unsafe { pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative) },
            0
        );
        class as i32
    }
}

/// Marks the environment prepared for a command that keeps the normal
/// priority. Private to AFT and removed before any child starts.
pub const CONTROL_ENV: &str = "AFT_COMMAND_KEEPS_PRIORITY";

/// Whether the command prepared with this environment gives way.
pub fn requested(environment: &HashMap<String, String>) -> bool {
    !environment.contains_key(CONTROL_ENV)
}

/// Record the setting in the environment prepared for one command. A mark
/// that is already there came from outside and doesn't count.
pub fn set_requested(environment: &mut HashMap<String, String>, enabled: bool) {
    environment.remove(CONTROL_ENV);
    if !enabled {
        environment.insert(CONTROL_ENV.to_owned(), "1".to_owned());
    }
}

/// Cap a new process and everything it starts at the "utility" quality of
/// service class, as `taskpolicy -c utility` does. macOS leaves the threads of
/// a command at their normal priority whatever its nice value is, and a
/// thread can also raise itself by choosing a class; the cap holds for both.
/// The lower "background" class would confine commands to the slow cores and
/// throttle their disk use even on a free computer.
#[cfg(target_os = "macos")]
pub(crate) fn cap_spawn(attributes: &mut libc::posix_spawnattr_t) {
    const QOS_CLASS_UTILITY: libc::c_uint = 0x11;
    extern "C" {
        fn posix_spawnattr_set_qos_class_np(
            attributes: *mut libc::posix_spawnattr_t,
            class: libc::c_uint,
        ) -> libc::c_int;
    }
    // SAFETY: the attributes are initialized. A refusal leaves them unchanged,
    // and the command then starts at the normal priority.
    unsafe { posix_spawnattr_set_qos_class_np(attributes, QOS_CLASS_UTILITY) };
}

/// The nice value of commands that give way. With all cores wanted by both, a
/// Linux command then gets about a tenth of a normal program's share.
#[cfg(all(unix, not(target_os = "macos")))]
pub const NICE: libc::c_int = 10;

/// Lower a command that std forks, once it leads its own session: install this
/// after the hook that creates the session.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn lower_after_fork(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the hook makes only async-signal-safe calls, on static buffers.
    unsafe {
        command.pre_exec(|| {
            lower_caller();
            #[cfg(target_os = "linux")]
            {
                let file = libc::open(
                    c"/proc/self/autogroup".as_ptr(),
                    libc::O_WRONLY | libc::O_CLOEXEC,
                );
                if file >= 0 {
                    libc::write(file, AUTOGROUP_NICE.as_ptr().cast(), AUTOGROUP_NICE.len());
                    libc::close(file);
                }
            }
            Ok(())
        })
    };
}

/// On Linux this lowers only the calling thread, elsewhere the whole process.
#[cfg(all(unix, not(target_os = "macos")))]
fn lower_caller() {
    // SAFETY: both calls take plain integers. A process that is already nicer
    // stays as it is.
    unsafe {
        if libc::getpriority(libc::PRIO_PROCESS, 0) < NICE {
            libc::setpriority(libc::PRIO_PROCESS, 0, NICE);
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
const AUTOGROUP_NICE: &[u8] = b"10";

#[cfg(target_os = "linux")]
mod linux {
    use super::AUTOGROUP_NICE;
    use std::collections::VecDeque;
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    /// Create a process with `create` on a short-lived lowered thread. A Linux
    /// thread has a nice value of its own and a new process copies it, so the
    /// child is lowered from its start, whichever launcher it runs first.
    /// Without a thread to spare, the child starts at the normal priority.
    pub fn create_lowered<T: Send>(create: impl FnOnce() -> T + Send) -> T {
        let create = Mutex::new(Some(create));
        let take = || {
            create
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .expect("the child is created once")
        };
        std::thread::scope(|scope| {
            let lowered = std::thread::Builder::new()
                .name("aft-give-way".into())
                .spawn_scoped(scope, || {
                    super::lower_caller();
                    take()()
                });
            match lowered {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                Err(_) => take()(),
            }
        })
    }

    /// The kernel accepts one change to a session's group weight every tenth
    /// of a second, counted for the whole computer.
    const RETRY: Duration = Duration::from_millis(110);
    /// Commands still waiting for their turn. Later ones keep only their own
    /// nice value.
    const MAX_WAITING: usize = 64;

    /// Lower the scheduling group of the session that `leader` leads.
    ///
    /// With `sched_autogroup_enabled`, the kernel first shares the processor
    /// evenly between sessions and only then looks at nice values inside each
    /// one. Every command leads its own session, so without this its nice
    /// value would count only against itself.
    pub fn lower_session(leader: u32) {
        // Opened while the child cannot have been reaped. The open file stays
        // with this process, even if its number is used again later.
        let Ok(file) = File::options()
            .write(true)
            .open(format!("/proc/{leader}/autogroup"))
        else {
            return;
        };
        if !refused_for_now(&file) {
            return;
        }
        static WAITING: Mutex<VecDeque<File>> = Mutex::new(VecDeque::new());
        let waiting = || WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        {
            let mut waiting = waiting();
            if waiting.len() >= MAX_WAITING {
                return;
            }
            waiting.push_back(file);
            if waiting.len() > 1 {
                return;
            }
        }
        // A file leaves the queue only after its last try, so a queue that was
        // empty before the push has no thread working on it.
        let worker = std::thread::Builder::new()
            .name("aft-give-way".into())
            .spawn(move || loop {
                std::thread::sleep(RETRY);
                let mut waiting = waiting();
                let Some(file) = waiting.front() else { return };
                if !refused_for_now(file) {
                    waiting.pop_front();
                }
                if waiting.is_empty() {
                    return;
                }
            });
        if worker.is_err() {
            WAITING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
        }
    }

    fn refused_for_now(mut file: &File) -> bool {
        file.write(AUTOGROUP_NICE)
            .is_err_and(|error| error.raw_os_error() == Some(libc::EAGAIN))
    }

    /// The weight that matches [`super::NICE`]; 100 is every group's default.
    const LOWERED_WEIGHT: &str = "11";
    const DEFAULT_WEIGHT: &str = "100";

    /// Give the group that holds all command scopes the weight that the newest
    /// command asks for. Between control groups the kernel compares only the
    /// groups' weights, never the nice values of the processes inside. Where
    /// the group has no weight file, nice values count, and nothing is needed
    /// here. A weight that is neither AFT's nor the default is the person's
    /// own and stays.
    pub fn weigh_command_group(group: &Path, give_way: bool) {
        let file = group.join("cpu.weight");
        let Ok(current) = std::fs::read_to_string(&file) else {
            return;
        };
        let (from, to) = if give_way {
            (DEFAULT_WEIGHT, LOWERED_WEIGHT)
        } else {
            (LOWERED_WEIGHT, DEFAULT_WEIGHT)
        };
        if current.trim() == from {
            // The file exists, so this never creates one outside a control group.
            let _ = File::options()
                .write(true)
                .open(&file)
                .and_then(|mut file| file.write_all(to.as_bytes()));
        }
    }
}

#[cfg(windows)]
pub use windows::*;

#[cfg(windows)]
mod windows {
    use std::collections::HashMap;
    use std::os::windows::io::RawHandle;
    use windows_sys::Win32::System::Threading::{SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS};

    /// The creation flags that start a command at its priority. Its children
    /// inherit the class unless they choose one themselves.
    pub fn creation_flags(environment: &HashMap<String, String>) -> u32 {
        if super::requested(environment) {
            BELOW_NORMAL_PRIORITY_CLASS
        } else {
            0
        }
    }

    /// Lower a process whose creation flags its caller could not choose.
    pub fn lower_process(process: RawHandle) {
        // SAFETY: the caller's handle is open for the length of this call.
        unsafe { SetPriorityClass(process.cast(), BELOW_NORMAL_PRIORITY_CLASS) };
    }
}
