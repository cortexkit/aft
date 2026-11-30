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
pub(crate) fn exclude_wait(elapsed: Duration, limit: Option<Instant>) {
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
    if expired() {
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
}
