//! Open Windows content through a short POSIX replacement race.

use std::fs::File;
use std::io;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING};

const OPEN_RETRY_BUDGET: Duration = Duration::from_millis(25);

/// Retry only transient-looking OS refusals from the open itself. A racing
/// POSIX replacement can give an open that started on the old file
/// `STATUS_FILE_DELETED`, reported as Win32 error 5. A persistent denial still
/// returns the OS error. Missing names and errors from checking or reading a
/// handle are not retried. The caller must still check the opened handle.
pub fn retry_read_open(open: impl FnMut() -> io::Result<File>) -> io::Result<File> {
    let mut started = None;
    retry_with(
        open,
        || started.get_or_insert_with(Instant::now).elapsed(),
        std::thread::sleep,
    )
}

fn retry_with<T>(
    mut open: impl FnMut() -> io::Result<T>,
    mut elapsed: impl FnMut() -> Duration,
    mut sleep: impl FnMut(Duration),
) -> io::Result<T> {
    loop {
        let result = open();
        if !result.as_ref().is_err_and(|error| {
            matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_ACCESS_DENIED | ERROR_DELETE_PENDING)
            )
        }) {
            return result;
        }
        let remaining = OPEN_RETRY_BUDGET.saturating_sub(elapsed());
        if remaining.is_zero() {
            return result;
        }
        sleep(Duration::from_millis(1).min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION};

    #[test]
    fn windows_open_retry_recovers_from_access_denied_and_delete_pending() {
        let sleeps = Cell::new(0);
        let mut results = [
            Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
            Err(io::Error::from_raw_os_error(ERROR_DELETE_PENDING as i32)),
            Ok(42),
        ]
        .into_iter();
        let result = retry_with(
            || results.next().expect("unexpected extra open"),
            || Duration::from_millis(sleeps.get()),
            |delay| {
                assert_eq!(delay, Duration::from_millis(1));
                sleeps.set(sleeps.get() + 1);
            },
        );
        assert_eq!(result.unwrap(), 42);
        assert_eq!(sleeps.get(), 2);
    }

    #[test]
    fn windows_open_retry_does_not_swallow_missing_or_sharing_errors() {
        for code in [ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION] {
            let error = retry_with::<()>(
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
        let elapsed = Cell::new(Duration::ZERO);
        let mut opens = 0;
        let error = retry_with::<()>(
            || {
                opens += 1;
                assert!(opens <= 26, "retried past the deadline");
                Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32))
            },
            || elapsed.get(),
            |delay| elapsed.set(elapsed.get() + delay),
        )
        .unwrap_err();
        assert_eq!(opens, 26);
        assert_eq!(elapsed.get(), Duration::from_millis(25));
        assert_eq!(error.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    }
}
