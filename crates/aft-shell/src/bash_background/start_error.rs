//! What a failed start of a command says to the agent.

use crate::process_spawn::{names_no_file_handles, NO_FILE_HANDLES, NO_FILE_HANDLES_CODE};
use crate::protocol::Response;

/// The text of `error`, which kept a command from starting. `foreground` says
/// that the caller waits for the command, so the text mustn't call it a
/// background command. Only call this while the command can't have run yet.
pub(super) fn text(error: String, foreground: bool) -> String {
    if names_no_file_handles(&error) {
        if error != NO_FILE_HANDLES {
            tracing::warn!(code = NO_FILE_HANDLES_CODE, error = %error, "a command could not start for lack of file handles");
        }
        return NO_FILE_HANDLES.to_owned();
    }
    if !foreground {
        return error;
    }
    // AFT's own words come before the first colon. A path or a system error
    // after it can hold the same word and stays as it is.
    let own = error.find(':').unwrap_or(error.len());
    match error[..own].find("background ") {
        Some(start) => {
            let mut error = error;
            error.replace_range(start..start + "background ".len(), "");
            error
        }
        None => error,
    }
}

/// The reply to a call whose command didn't start, with `code` unless AFT ran
/// out of file handles.
pub fn reply(request_id: &str, code: &str, error: impl Into<String>) -> Response {
    let error = error.into();
    if names_no_file_handles(&error) {
        if error != NO_FILE_HANDLES {
            tracing::warn!(code = NO_FILE_HANDLES_CODE, error = %error, "a command could not start for lack of file handles");
        }
        return Response::error_with_data(
            request_id,
            NO_FILE_HANDLES_CODE,
            NO_FILE_HANDLES,
            serde_json::json!({ "retryable": true }),
        );
    }
    Response::error(request_id, code, error)
}

/// Runs `spawn`, unless a test wants every start on its thread to fail.
#[cfg(unix)]
pub(super) fn or_injected<T>(spawn: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(error) = fault::injected() {
        return Err(error);
    }
    spawn()
}

/// Makes every process start on this thread fail with one system error.
#[cfg(any(test, feature = "test-support"))]
pub mod fault {
    use std::cell::Cell;

    thread_local! {
        static ERRNO: Cell<Option<i32>> = const { Cell::new(None) };
    }

    pub fn with_errno<T>(errno: i32, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<i32>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ERRNO.with(|slot| slot.set(self.0));
            }
        }
        let _restore = Restore(ERRNO.with(|slot| slot.replace(Some(errno))));
        run()
    }

    #[cfg(unix)]
    pub(super) fn injected() -> Option<std::io::Error> {
        ERRNO.with(Cell::get).map(std::io::Error::from_raw_os_error)
    }
}

#[cfg(test)]
#[path = "start_error_tests.rs"]
mod tests;
