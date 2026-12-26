//! Thread CPU samples, never process CPU or elapsed wall time.

use std::thread::ThreadId;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub struct ThreadCpuSample {
    thread: ThreadId,
    cpu: Duration,
}

impl ThreadCpuSample {
    pub fn now() -> Option<Self> {
        Some(Self {
            thread: std::thread::current().id(),
            cpu: thread_cpu_time()?,
        })
    }

    pub fn elapsed(start: Option<Self>, end: Option<Self>) -> Option<Duration> {
        let (start, end) = (start?, end?);
        if start.thread != end.thread {
            return None;
        }
        end.cpu.checked_sub(start.cpu)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn thread_cpu_time() -> Option<Duration> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // The OS initializes the timespec on success; no clock value is used on failure.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) } != 0 {
        return None;
    }
    let time = unsafe { time.assume_init() };
    Some(Duration::new(
        time.tv_sec.try_into().ok()?,
        time.tv_nsec.try_into().ok()?,
    ))
}

#[cfg(windows)]
fn thread_cpu_time() -> Option<Duration> {
    // GetThreadTimes is tick-quantized: a sub-millisecond phase can be charged
    // an entire timer tick. Thread cycles have no reliable portable conversion
    // to CPU time, so report unknown rather than a misleading duration.
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn thread_cpu_time() -> Option<Duration> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_phase_clock_failure_is_unknown() {
        assert_eq!(ThreadCpuSample::elapsed(None, ThreadCpuSample::now()), None);
        assert_eq!(ThreadCpuSample::elapsed(ThreadCpuSample::now(), None), None);
    }

    #[cfg(windows)]
    #[test]
    fn cpu_phase_windows_clock_is_unknown() {
        assert_eq!(thread_cpu_time(), None);
        assert!(ThreadCpuSample::now().is_none());
    }
}
