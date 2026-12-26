//! Kernel exit observation without taking ownership of the child handle.
#[cfg(any(unix, test))]
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

/// Dropping a foreground wait stops its observer, even if the command continues
/// in the background. The observer's thread sleeps in the kernel until either
/// the process exits or this drop wakes it.
#[doc(hidden)]
pub struct ForegroundExitObserver {
    stopping: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cancel: CancelSender,
}

impl Drop for ForegroundExitObserver {
    fn drop(&mut self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        self.cancel.wake();
    }
}

pub(crate) fn observe_foreground_exit(
    pid: u32,
    wake: impl FnOnce() + Send + 'static,
) -> std::io::Result<ForegroundExitObserver> {
    // Darwin refuses to arm (ESRCH) once the child has begun exiting, while
    // waitpid still reports it running until it becomes a zombie. Simulate
    // that refusal for a child that has not exited yet; only the result of
    // opening is replaced, so handling of the refusal below stays real.
    #[cfg(all(unix, feature = "test-hooks"))]
    let opened = match std::env::var_os("AFT_TEST_BASH_EXIT_ARM_REFUSED_DIR") {
        Some(dir) => std::fs::write(std::path::Path::new(&dir).join("arm-refused"), b"")
            .and(Err(std::io::Error::from_raw_os_error(libc::ESRCH))),
        None => ProcessExit::open(pid),
    };
    #[cfg(not(all(unix, feature = "test-hooks")))]
    let opened = ProcessExit::open(pid);
    // Darwin refuses to arm with ESRCH once the child has begun exiting: the
    // kernel hides it from lookups well before it becomes a reapable zombie.
    // The registry still holds the child and has not reaped it, so ESRCH means
    // the exit is under way; watch for reapability alone instead of giving up
    // and leaving the waiter with only its periodic status reads. Linux's
    // pidfd_open cannot refuse a child that has not been reaped, so there this
    // branch only runs when a test hook simulates the refusal.
    let monitor = match opened {
        Ok(monitor) => Some(monitor),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => None,
        Err(error) => return Err(error),
    };
    let (cancel, cancelled) = cancel_pair()?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    #[cfg(all(unix, feature = "test-hooks"))]
    let early_exit = std::env::var_os("AFT_TEST_BASH_EARLY_EXIT_DIR");
    #[cfg(unix)]
    let reap_bound = reap_confirm_bound();
    std::thread::Builder::new()
        .name("aft-foreground-exit".into())
        .spawn(move || {
            let Some(monitor) = monitor else {
                #[cfg(unix)]
                wait_until_reapable(pid, &stopping, reap_bound);
                wake();
                return;
            };
            while !stopping.load(std::sync::atomic::Ordering::Acquire) {
                // Darwin can report NOTE_EXIT before the child can be reaped.
                // Substitute that first ready result without reaping the child.
                #[cfg(all(unix, feature = "test-hooks"))]
                let result = match &early_exit {
                    Some(dir) => std::fs::write(std::path::Path::new(dir).join("notified"), b"")
                        .map(|()| true),
                    None => monitor.wait_or_cancelled(&cancelled),
                };
                #[cfg(not(all(unix, feature = "test-hooks")))]
                let result = monitor.wait_or_cancelled(&cancelled);
                #[cfg(test)]
                tests::record_wake(pid);
                match result {
                    Ok(false) => continue,
                    Ok(true) => {
                        // Darwin publishes NOTE_EXIT before the child becomes
                        // a zombie, so the waiter's status read could still
                        // find it running and no second event would follow.
                        // Linux runs the same check: its pidfd is only ready
                        // once the child can be reaped, so the check costs one
                        // waitid call that succeeds at once, and it keeps the
                        // regression tests for this path running on Linux.
                        #[cfg(unix)]
                        wait_until_reapable(pid, &stopping, reap_bound);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        log::debug!(
                            "foreground exit observer failed; using poll fallback: {error}"
                        );
                    }
                }
                wake();
                break;
            }
        })?;
    Ok(ForegroundExitObserver {
        stopping: stop,
        cancel,
    })
}

/// Ends an observer's kernel wait. A byte is written rather than the stream
/// closed: a command started meanwhile can briefly hold a copy of the
/// descriptor, and then a close alone would wake nobody.
#[cfg(unix)]
struct CancelSender(std::os::unix::net::UnixStream);

#[cfg(unix)]
struct CancelReceiver(std::os::unix::net::UnixStream);

#[cfg(unix)]
fn cancel_pair() -> std::io::Result<(CancelSender, CancelReceiver)> {
    let (sender, receiver) = std::os::unix::net::UnixStream::pair()?;
    Ok((CancelSender(sender), CancelReceiver(receiver)))
}

#[cfg(unix)]
impl CancelSender {
    fn wake(&self) {
        use std::io::Write;
        let _ = (&self.0).write_all(&[1]);
    }
}

/// Ends an observer's kernel wait through an event that stays signalled.
#[cfg(windows)]
struct CancelSender(std::sync::Arc<std::os::windows::io::OwnedHandle>);

#[cfg(windows)]
struct CancelReceiver(std::sync::Arc<std::os::windows::io::OwnedHandle>);

#[cfg(windows)]
fn cancel_pair() -> std::io::Result<(CancelSender, CancelReceiver)> {
    use std::os::windows::io::FromRawHandle;
    let event = unsafe {
        windows_sys::Win32::System::Threading::CreateEventW(
            std::ptr::null(),
            1,
            0,
            std::ptr::null(),
        )
    };
    if event.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let event =
        std::sync::Arc::new(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(event) });
    Ok((CancelSender(event.clone()), CancelReceiver(event)))
}

#[cfg(windows)]
impl CancelSender {
    fn wake(&self) {
        use std::os::windows::io::AsRawHandle;
        // The handle stays open for as long as this sender does.
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.0.as_raw_handle()) };
    }
}

/// First pause between reapability checks after an exit signal. On Darwin the
/// child normally becomes reapable well under a millisecond after the signal.
#[cfg(unix)]
const REAP_CONFIRM_FIRST_STEP: Duration = Duration::from_micros(50);
/// Longest pause between reapability checks.
#[cfg(unix)]
const REAP_CONFIRM_MAX_STEP: Duration = Duration::from_millis(2);
/// How long to keep checking before waking the waiter anyway. Past this its
/// own status read decides, exactly as it did before these checks existed, so
/// a check that never succeeds (for example a reused PID) cannot delay a reply
/// by more than this.
#[cfg(unix)]
const REAP_CONFIRM_BOUND: Duration = Duration::from_secs(1);

/// The reapability bound for one observer: always `REAP_CONFIRM_BOUND` in
/// production. Tests that release a held child some time after a simulated
/// exit signal raise it, so a loaded runner cannot outlast the bound and turn
/// a correct wake into a missed one.
#[cfg(unix)]
fn reap_confirm_bound() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(ms) = std::env::var("AFT_TEST_BASH_REAP_CONFIRM_BOUND_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    REAP_CONFIRM_BOUND
}

/// Doubling pauses between reapability checks, capped per step and in total.
#[cfg(unix)]
struct ReapBackoff {
    started: Instant,
    bound: Duration,
    step: Duration,
}

#[cfg(unix)]
impl ReapBackoff {
    fn new(started: Instant, bound: Duration) -> Self {
        Self {
            started,
            bound,
            step: REAP_CONFIRM_FIRST_STEP,
        }
    }

    /// The pause before the next check, or `None` once the bound has passed.
    fn next_delay(&mut self, now: Instant) -> Option<Duration> {
        let remaining = self
            .bound
            .checked_sub(now.saturating_duration_since(self.started))?;
        if remaining.is_zero() {
            return None;
        }
        let delay = self.step.min(remaining);
        self.step = (self.step * 2).min(REAP_CONFIRM_MAX_STEP);
        Some(delay)
    }
}

/// Returns once `pid` can be reaped, the bound passes, or the wait is dropped.
/// Never reaps: the registry's status read owns reaping and the exit status.
#[cfg(unix)]
fn wait_until_reapable(pid: u32, stopping: &std::sync::atomic::AtomicBool, bound: Duration) {
    let mut backoff = ReapBackoff::new(Instant::now(), bound);
    #[cfg(feature = "test-hooks")]
    let mut held_reported = false;
    while !stopping.load(std::sync::atomic::Ordering::Acquire) {
        if child_reapable(pid) {
            return;
        }
        // The early-exit test holds the child after a simulated exit signal
        // and releases it only once the wake path has looked at the held
        // child. Here that look is this check finding it not reapable yet;
        // without this check, it is the waiter's status read finding it
        // still running, which the wait loop reports instead.
        #[cfg(feature = "test-hooks")]
        if !held_reported {
            held_reported = true;
            if let Some(dir) = std::env::var_os("AFT_TEST_BASH_EARLY_EXIT_DIR") {
                let _ = std::fs::write(std::path::Path::new(&dir).join("reap-pending"), b"");
            }
        }
        let Some(delay) = backoff.next_delay(Instant::now()) else {
            log::debug!("exited child {pid} not reapable after {bound:?}; waking anyway");
            return;
        };
        std::thread::sleep(delay);
    }
}

/// Whether a status read would reap `pid` now, leaving it unreaped (`WNOWAIT`).
/// Errors count as reapable so the waiter reads status at once; that includes
/// `ECHILD` when the registry has already reaped the child.
#[cfg(unix)]
fn child_reapable(pid: u32) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result < 0 {
        return std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted;
    }
    // With WNOHANG and no exited child, waitid succeeds and leaves si_pid zero.
    let reported = unsafe { info.si_pid() };
    reported != 0
}

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct AdoptedExit {
    initialized: bool,
    exited: bool,
    #[cfg(unix)]
    monitor: Option<ProcessExit>,
    fallback: MarkerBackoff,
}

#[cfg(unix)]
impl AdoptedExit {
    pub(crate) fn marker_due(&mut self, pid: Option<u32>, now: Instant) -> bool {
        if self.exited {
            return true;
        }
        #[cfg(unix)]
        {
            if !self.initialized {
                self.initialized = true;
                self.monitor = pid.and_then(|pid| ProcessExit::open(pid).ok());
            }
            if let Some(monitor) = &self.monitor {
                match monitor.exited() {
                    Ok(exited) => {
                        self.exited = exited;
                        return exited;
                    }
                    Err(_) => self.monitor = None,
                }
            }
        }
        #[cfg(not(unix))]
        let _ = pid;
        self.fallback.due(now)
    }
}

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct MarkerBackoff {
    next: Option<Instant>,
    interval: Option<Duration>,
}

#[cfg(unix)]
impl MarkerBackoff {
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        let interval = self.interval.unwrap_or(Duration::from_millis(500));
        self.next = Some(now + interval);
        self.interval = Some((interval * 2).min(Duration::from_secs(5)));
        true
    }
}

#[cfg(unix)]
struct ProcessExit(std::os::fd::OwnedFd);

#[cfg(windows)]
struct ProcessExit(std::os::windows::io::OwnedHandle);

#[cfg(unix)]
impl ProcessExit {
    #[cfg(target_os = "linux")]
    fn open(pid: u32) -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(unsafe {
            std::os::fd::OwnedFd::from_raw_fd(fd as i32)
        }))
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn open(pid: u32) -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let monitor = Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
        // kqueue does not set close-on-exec: detached commands must not inherit it.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        event.ident = pid as _;
        event.filter = libc::EVFILT_PROC;
        event.flags = libc::EV_ADD | libc::EV_ONESHOT;
        event.fflags = libc::NOTE_EXIT;
        let result = unsafe {
            libc::kevent(
                monitor.0.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(monitor)
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    fn open(_pid: u32) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no kernel exit observer",
        ))
    }

    #[cfg(target_os = "linux")]
    fn exited(&self) -> std::io::Result<bool> {
        self.poll(None, 0)
    }

    /// Waits for the exit or for `cancelled`, whichever comes first, and
    /// returns whether the process has exited.
    #[cfg(target_os = "linux")]
    fn wait_or_cancelled(&self, cancelled: &CancelReceiver) -> std::io::Result<bool> {
        self.poll(Some(cancelled), -1)
    }

    #[cfg(target_os = "linux")]
    fn poll(&self, cancelled: Option<&CancelReceiver>, timeout_ms: i32) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;
        let entry = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // poll ignores entries with a negative descriptor.
        let mut polled = [
            entry(self.0.as_raw_fd()),
            entry(cancelled.map_or(-1, |cancelled| cancelled.0.as_raw_fd())),
        ];
        let result = unsafe {
            libc::poll(
                polled.as_mut_ptr(),
                polled.len() as libc::nfds_t,
                timeout_ms,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if polled[0].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(std::io::Error::other("invalid pidfd"));
        }
        Ok(polled[0].revents & (libc::POLLIN | libc::POLLHUP) != 0)
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn exited(&self) -> std::io::Result<bool> {
        self.next_event(Some(Duration::ZERO))
    }

    /// Waits for the exit or for `cancelled`, whichever comes first, and
    /// returns whether the process has exited.
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn wait_or_cancelled(&self, cancelled: &CancelReceiver) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        event.ident = cancelled.0.as_raw_fd() as _;
        event.filter = libc::EVFILT_READ;
        event.flags = libc::EV_ADD;
        // Adding the same filter again after an interrupted wait changes nothing.
        let result = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        self.next_event(None)
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn next_event(&self, duration: Option<Duration>) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;
        let mut event: libc::kevent = unsafe { std::mem::zeroed() };
        let timeout = duration.map(|duration| libc::timespec {
            tv_sec: duration.as_secs() as _,
            tv_nsec: duration.subsec_nanos() as _,
        });
        let result = unsafe {
            libc::kevent(
                self.0.as_raw_fd(),
                std::ptr::null(),
                0,
                &mut event,
                1,
                timeout
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if result > 0 && event.flags & libc::EV_ERROR != 0 {
            return Err(std::io::Error::from_raw_os_error(event.data as i32));
        }
        // A stream's fflags mean something else than a process's.
        Ok(result > 0 && event.filter == libc::EVFILT_PROC && event.fflags & libc::NOTE_EXIT != 0)
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    fn exited(&self) -> std::io::Result<bool> {
        Ok(false)
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    fn wait_or_cancelled(&self, _cancelled: &CancelReceiver) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no kernel exit observer",
        ))
    }
}

#[cfg(windows)]
impl ProcessExit {
    fn open(pid: u32) -> std::io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        // The Windows process handle needs only the SYNCHRONIZE access right;
        // it is not used to query or terminate the process or reap the child.
        let handle =
            unsafe { windows_sys::Win32::System::Threading::OpenProcess(0x0010_0000, 0, pid) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(handle)
        }))
    }

    /// Waits for the exit or for `cancelled`, whichever comes first, and
    /// returns whether the process has exited.
    fn wait_or_cancelled(&self, cancelled: &CancelReceiver) -> std::io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};
        let handles = [self.0.as_raw_handle(), cancelled.0.as_raw_handle()];
        // With both signalled, the result names the first: the process.
        let result =
            unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE) };
        match result.wrapping_sub(WAIT_OBJECT_0) {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    fn wakes() -> &'static Mutex<HashMap<u32, usize>> {
        static WAKES: OnceLock<Mutex<HashMap<u32, usize>>> = OnceLock::new();
        WAKES.get_or_init(Default::default)
    }

    /// Counts how often the observer of `pid` came back from the kernel.
    pub(super) fn record_wake(pid: u32) {
        *wakes().lock().unwrap().entry(pid).or_default() += 1;
    }

    /// While a command runs, its observer stays asleep in the kernel. Dropping
    /// it ends its thread at once, without reporting an exit.
    #[test]
    fn foreground_exit_observer_sleeps_until_it_is_dropped() {
        #[cfg(unix)]
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("ping.exe")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let observer = observe_foreground_exit(child.id(), move || tx.send(()).unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(450));
        assert_eq!(
            wakes().lock().unwrap().get(&child.id()),
            None,
            "the observer woke up although nothing happened"
        );
        drop(observer);
        // The thread owns the sender, so its end closes the channel.
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(30)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
            "the dropped observer must end without reporting an exit"
        );
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn foreground_exit_observer_signals_without_reaping() {
        #[cfg(unix)]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 0.1; exit 7"])
            .spawn()
            .unwrap();
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 2 127.0.0.1 >NUL & exit 7"])
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _observer = observe_foreground_exit(child.id(), move || tx.send(()).unwrap()).unwrap();
        rx.recv_timeout(Duration::from_secs(30))
            .expect("kernel exit wake");
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[cfg(unix)]
    #[test]
    fn reap_confirmation_backoff_doubles_to_its_cap_and_stops_at_the_bound() {
        let start = Instant::now();
        let mut backoff = ReapBackoff::new(start, REAP_CONFIRM_BOUND);
        let mut now = start;
        let mut delays = Vec::new();
        while let Some(delay) = backoff.next_delay(now) {
            delays.push(delay);
            now += delay;
        }
        let micros = |us| Duration::from_micros(us);
        assert_eq!(
            delays[..7],
            [
                micros(50),
                micros(100),
                micros(200),
                micros(400),
                micros(800),
                micros(1600),
                micros(2000)
            ]
        );
        assert!(delays.iter().all(|delay| *delay <= REAP_CONFIRM_MAX_STEP));
        // The last pause is trimmed so the total lands exactly on the bound.
        assert_eq!(delays.iter().sum::<Duration>(), REAP_CONFIRM_BOUND);
        // A check that starts after the bound has passed pauses no more.
        assert_eq!(
            ReapBackoff::new(start, REAP_CONFIRM_BOUND).next_delay(start + REAP_CONFIRM_BOUND),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn watchdog_cost_marker_fallback_backs_off_to_five_seconds() {
        let mut backoff = MarkerBackoff::default();
        let now = Instant::now();
        let mut probes = 0;
        for tick in 0..120 {
            probes += usize::from(backoff.due(now + Duration::from_millis(tick * 500)));
        }
        assert_eq!(
            probes, 15,
            "long-run fallback must not resolve artifacts 120 times/minute"
        );
    }

    #[cfg(unix)]
    #[test]
    fn watchdog_cost_kernel_observer_reports_exit_without_marker() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let monitor = ProcessExit::open(child.id()).unwrap();
        assert!(!monitor.exited().unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(monitor.exited().unwrap());
    }
}
