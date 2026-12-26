//! How long something has run, without the time in which the computer slept.
//!
//! `Instant` can't answer that: on Windows it goes on during sleep, and it
//! can't be saved for the next AFT process. This clock belongs to the computer,
//! so a later process can go on from a saved reading until the computer
//! restarts.

use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

static PROCESS_START: OnceLock<Duration> = OnceLock::new();

/// Called at entry so lazy initialization cannot count from a later request.
pub fn mark_process_start() {
    PROCESS_START.get_or_init(now);
}

/// Awake time observed in this process only. Library callers that do not
/// mark their entry start counting at the first read, never at system boot.
pub fn process_elapsed() -> Duration {
    let start = *PROCESS_START.get_or_init(now);
    now().saturating_sub(start)
}

/// Give people and agents time to return to waiting questions and results.
pub const RETURN_GRACE: Duration = Duration::from_secs(8 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwakeTime {
    /// How much had passed when the clock was read.
    used_ms: u64,
    clock_ms: u64,
    /// The start of the computer that `clock_ms` belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
}

impl AwakeTime {
    pub fn start() -> Self {
        Self::with_used(Duration::ZERO)
    }

    /// Counts from now, with `used` already on it.
    pub fn with_used(used: Duration) -> Self {
        Self {
            used_ms: millis(used),
            clock_ms: millis(now()),
            boot: boot_id(),
        }
    }

    pub fn elapsed(&self) -> Duration {
        Duration::from_millis(self.used_ms) + self.since_reading()
    }

    /// Puts the time that has passed into the part that also counts after the
    /// computer restarts.
    pub fn settle(&mut self) {
        *self = Self::with_used(self.elapsed());
    }

    /// Goes on from a saved reading. After a restart of the computer the clock
    /// is another one, so only the saved time counts.
    pub fn resumed(self) -> Self {
        if self.boot.is_some() && self.boot == boot_id() {
            self
        } else {
            Self::with_used(Duration::from_millis(self.used_ms))
        }
    }

    fn since_reading(&self) -> Duration {
        now().saturating_sub(Duration::from_millis(self.clock_ms))
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn boot_id() -> Option<String> {
    static BOOT: OnceLock<Option<String>> = OnceLock::new();
    #[cfg(windows)]
    let read = crate::fs_lock::windows_boot_id;
    #[cfg(not(windows))]
    let read = || subc_os::boot_id::current().ok();
    BOOT.get_or_init(read).clone()
}

/// The time since the computer started that it was awake.
#[cfg(windows)]
fn now() -> Duration {
    let mut ticks = 0_u64;
    // SAFETY: `ticks` is writable for the whole call.
    let read = unsafe {
        windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime(&mut ticks)
    };
    // It fails only for an invalid pointer.
    assert_ne!(read, 0, "clock without sleep unavailable");
    // One tick is 100 nanoseconds.
    Duration::from_micros(ticks / 10)
}

#[cfg(unix)]
fn now() -> Duration {
    // Darwin's CLOCK_MONOTONIC includes sleep; Linux's does not.
    #[cfg(target_os = "macos")]
    let id = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    let id = libc::CLOCK_MONOTONIC;
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the timespec on success.
    let result = unsafe { libc::clock_gettime(id, time.as_mut_ptr()) };
    assert_eq!(result, 0, "clock without sleep unavailable");
    // SAFETY: the successful clock_gettime call initialized time.
    let time = unsafe { time.assume_init() };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_saved_time_goes_on_until_the_computer_restarts() {
        let mut saved = AwakeTime::with_used(5 * MINUTE);
        // Read a minute ago, or as far back as this computer has been awake.
        let since = MINUTE.min(now());
        saved.clock_ms -= millis(since);
        let resumed = |saved: &AwakeTime| {
            let saved = serde_json::to_string(saved).unwrap();
            let time: AwakeTime = serde_json::from_str(&saved).unwrap();
            time.resumed().elapsed()
        };
        assert!(resumed(&saved) >= 5 * MINUTE + since);

        saved.boot = Some("another start".into());
        let after_restart = resumed(&saved);
        assert!(after_restart >= 5 * MINUTE);
        assert!(after_restart < 5 * MINUTE + since, "{after_restart:?}");
    }
}
