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
    use std::cell::RefCell;

    type StartFault = Box<dyn Fn() -> i32>;

    thread_local! {
        static ERRNO: RefCell<Option<StartFault>> = const { RefCell::new(None) };
    }

    pub fn with_errno<T>(errno: i32, run: impl FnOnce() -> T) -> T {
        with_errno_at_start(move || errno, run)
    }

    /// Select the errno after the service can hand back a saved task ID, but
    /// before it creates the child. Pausing here lets a test force that reply.
    pub fn with_errno_at_start<T>(errno: impl Fn() -> i32 + 'static, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<StartFault>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ERRNO.with(|slot| *slot.borrow_mut() = self.0.take());
            }
        }
        let _restore = Restore(ERRNO.with(|slot| slot.replace(Some(Box::new(errno)))));
        run()
    }

    #[cfg(unix)]
    pub(super) fn injected() -> Option<std::io::Error> {
        ERRNO.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|errno| std::io::Error::from_raw_os_error(errno()))
        })
    }
}

#[cfg(test)]
#[path = "start_error_tests.rs"]
mod tests;
