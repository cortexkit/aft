//! Cooperative deadline for synchronous work on the calling thread.

use std::cell::Cell;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct Deadline {
    at: Instant,
    enclosing_limit: Option<Instant>,
}

thread_local! {
    static DEADLINE: Cell<Option<Deadline>> = const { Cell::new(None) };
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkDeadlineExceeded;

pub fn current() -> Option<Instant> {
    DEADLINE.get().map(|deadline| deadline.at)
}

pub fn expired() -> bool {
    current().is_some_and(|deadline| Instant::now() >= deadline)
}

/// Give a separate wait back to the active work budget, subject to both the
/// supplied cap and any enclosing work deadline.
// Public only so the aft-net URL fetcher can exclude secret-approval time from the caller's work deadline.
#[doc(hidden)]
pub fn exclude_wait(elapsed: Duration, limit: Option<Instant>) {
    if let Some(mut deadline) = DEADLINE.get() {
        let extended = deadline.at + elapsed;
        deadline.at = limit
            .into_iter()
            .chain(deadline.enclosing_limit)
            .fold(extended, Instant::min);
        DEADLINE.set(Some(deadline));
    }
}

/// Apply a deadline without extending any enclosing deadline. CPU stages may
/// check it between units of work; it cannot interrupt an arbitrary call.
pub fn run<T>(deadline: Instant, work: impl FnOnce() -> T) -> Result<T, WorkDeadlineExceeded> {
    run_with_late_result(deadline, work, |_| false)
}

/// Apply a work deadline, retaining a result selected by `keep_late` even when
/// the deadline passed. This lets an inner bounded operation return its own
/// more specific failure instead of having the outer deadline replace it.
pub fn run_with_late_result<T>(
    deadline: Instant,
    work: impl FnOnce() -> T,
    keep_late: impl FnOnce(&T) -> bool,
) -> Result<T, WorkDeadlineExceeded> {
    struct Restore(Option<Deadline>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DEADLINE.set(self.0);
        }
    }
    let enclosing_limit = current();
    let deadline = Deadline {
        at: enclosing_limit.map_or(deadline, |outer| outer.min(deadline)),
        enclosing_limit,
    };
    let _restore = Restore(DEADLINE.replace(Some(deadline)));
    if expired() {
        return Err(WorkDeadlineExceeded);
    }
    let result = work();
    if expired() && !keep_late(&result) {
        return Err(WorkDeadlineExceeded);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_deadline_keeps_the_earlier_deadline_and_restores_it() {
        let now = Instant::now();
        let outer = now + Duration::from_secs(10);
        run(outer, || {
            run(outer + Duration::from_secs(1), || {
                assert_eq!(current(), Some(outer));
            })
            .unwrap();
            assert_eq!(
                run(now, || panic!("ran after the deadline")),
                Err(WorkDeadlineExceeded)
            );
            assert_eq!(current(), Some(outer));
        })
        .unwrap();
        assert_eq!(current(), None);
    }

    #[test]
    fn work_deadline_excludes_wait_without_extending_the_reply_or_enclosing_limits() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        run(at(10), || {
            exclude_wait(Duration::from_secs(2), Some(at(15)));
            assert_eq!(current(), Some(at(12)));
            exclude_wait(Duration::from_secs(8), Some(at(15)));
            assert_eq!(current(), Some(at(15)));
            run(at(9), || {
                exclude_wait(Duration::from_secs(8), Some(at(16)));
                assert_eq!(current(), Some(at(15)));
            })
            .unwrap();
            assert_eq!(current(), Some(at(15)));
        })
        .unwrap();
        assert_eq!(current(), None);
    }

    #[test]
    fn work_deadline_only_preserves_selected_late_results() {
        let finish_late = |deadline: Instant| {
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                std::thread::sleep(left);
            }
            "residual_check_timeout"
        };

        let deadline = Instant::now() + Duration::from_millis(5);
        let kept = run_with_late_result(deadline, || finish_late(deadline), |_| true);
        assert_eq!(kept, Ok("residual_check_timeout"));
        assert_eq!(current(), None);

        let deadline = Instant::now() + Duration::from_millis(5);
        let discarded = run(deadline, || finish_late(deadline));
        assert_eq!(discarded, Err(WorkDeadlineExceeded));
        assert_eq!(current(), None);
    }
}
