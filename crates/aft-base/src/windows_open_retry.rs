//! Open Windows content through a short POSIX replacement race.

use std::fs::File;
use std::io;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING, ERROR_FILE_NOT_FOUND,
};

const REFUSAL_BUDGET: Duration = Duration::from_millis(25);
const NAME_GAP_BUDGET: Duration = Duration::from_secs(1);

/// Retry an open that races POSIX replacement. The old file can give a brief
/// refusal, and the name itself can disappear for hundreds of milliseconds.
/// Retry missing names only if an earlier check observed the file, so an
/// ordinary missing path fails immediately. The caller must still check the
/// opened handle; errors from checking or reading it are not retried.
pub fn retry_read_open(
    observed_file: bool,
    deadline: Option<Instant>,
    open: impl FnMut() -> io::Result<File>,
) -> io::Result<File> {
    retry_with(
        observed_file,
        deadline,
        open,
        Instant::now,
        std::thread::sleep,
    )
}

fn retry_with<T>(
    observed_file: bool,
    deadline: Option<Instant>,
    mut open: impl FnMut() -> io::Result<T>,
    mut clock: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> io::Result<T> {
    let mut started = None;
    loop {
        let result = open();
        let (budget, delay) = match result.as_ref().err().and_then(io::Error::raw_os_error) {
            Some(code) if matches!(code as u32, ERROR_ACCESS_DENIED | ERROR_DELETE_PENDING) => {
                (REFUSAL_BUDGET, Duration::from_millis(1))
            }
            Some(code) if observed_file && code as u32 == ERROR_FILE_NOT_FOUND => {
                (NAME_GAP_BUDGET, Duration::from_millis(10))
            }
            _ => return result,
        };
        let now = clock();
        // Change the cap with the error code, but never restart the clock.
        let retry_until = *started.get_or_insert(now) + budget;
        let retry_until = deadline.map_or(retry_until, |at| at.min(retry_until));
        let remaining = retry_until.saturating_duration_since(now);
        if remaining.is_zero() {
            return result;
        }
        sleep(delay.min(remaining));
        if clock() >= retry_until {
            return result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use windows_sys::Win32::Foundation::{ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION};

    struct FakeClock {
        start: Instant,
        elapsed: Cell<Duration>,
    }

    impl FakeClock {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                elapsed: Cell::new(Duration::ZERO),
            }
        }

        fn now(&self) -> Instant {
            self.start + self.elapsed.get()
        }

        fn sleep(&self, delay: Duration) {
            self.elapsed.set(self.elapsed.get() + delay);
        }
    }

    #[test]
    fn windows_open_retry_recovers_from_access_denied_and_delete_pending() {
        let clock = FakeClock::new();
        let mut results = [
            Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
            Err(io::Error::from_raw_os_error(ERROR_DELETE_PENDING as i32)),
            Ok(42),
        ]
        .into_iter();
        let result = retry_with(
            false,
            None,
            || results.next().expect("unexpected extra open"),
            || clock.now(),
            |delay| clock.sleep(delay),
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(clock.elapsed.get(), Duration::from_millis(2));
    }

    #[test]
    fn windows_open_retry_returns_unobserved_missing_and_other_errors_immediately() {
        for (observed, code) in [
            (false, ERROR_FILE_NOT_FOUND),
            (true, ERROR_PATH_NOT_FOUND),
            (true, ERROR_SHARING_VIOLATION),
        ] {
            let error = retry_with::<()>(
                observed,
                None,
                || Err(io::Error::from_raw_os_error(code as i32)),
                || panic!("a non-retryable error must return immediately"),
                |_| panic!("a non-retryable error must not sleep"),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(code as i32));
        }
    }

    #[test]
    fn windows_open_retry_returns_persistent_denial_at_deadline() {
        assert_persistent_error(true, ERROR_ACCESS_DENIED, None, Duration::from_millis(25));
        assert_persistent_error(true, ERROR_DELETE_PENDING, None, Duration::from_millis(25));
    }

    #[test]
    fn windows_open_retry_recovers_from_a_name_gap_longer_than_a_brief_refusal() {
        let clock = FakeClock::new();
        let result = retry_with(
            true,
            None,
            || match clock.elapsed.get().as_millis() {
                0 => Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
                1..=450 => Err(io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND as i32)),
                _ => Ok(42),
            },
            || clock.now(),
            |delay| clock.sleep(delay),
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(clock.elapsed.get(), Duration::from_millis(451));
    }

    #[test]
    fn windows_open_retry_bounds_persistent_missing_by_own_and_caller_deadlines() {
        assert_persistent_error(true, ERROR_FILE_NOT_FOUND, None, Duration::from_secs(1));
        let shorter = Duration::from_millis(23);
        assert_persistent_error(true, ERROR_FILE_NOT_FOUND, Some(shorter), shorter);
    }

    fn assert_persistent_error(
        observed: bool,
        code: u32,
        deadline: Option<Duration>,
        expected: Duration,
    ) {
        let clock = FakeClock::new();
        let error = retry_with::<()>(
            observed,
            deadline.map(|limit| clock.start + limit),
            || {
                assert!(
                    clock.elapsed.get() < expected,
                    "opened at or past the deadline"
                );
                Err(io::Error::from_raw_os_error(code as i32))
            },
            || clock.now(),
            |delay| clock.sleep(delay),
        )
        .unwrap_err();
        assert_eq!(clock.elapsed.get(), expected);
        assert_eq!(error.raw_os_error(), Some(code as i32));
    }
}
