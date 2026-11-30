//! Cooperative deadline for synchronous work on the calling thread.

use std::cell::Cell;
use std::time::Instant;

thread_local! {
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkDeadlineExceeded;

pub fn current() -> Option<Instant> {
    DEADLINE.get()
}

pub fn expired() -> bool {
    current().is_some_and(|deadline| Instant::now() >= deadline)
}

/// Apply a deadline without extending any enclosing deadline. CPU stages may
/// check it between units of work; it cannot interrupt an arbitrary call.
pub fn run<T>(deadline: Instant, work: impl FnOnce() -> T) -> Result<T, WorkDeadlineExceeded> {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DEADLINE.set(self.0);
        }
    }
    let deadline = current().map_or(deadline, |outer| outer.min(deadline));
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
    use std::time::Duration;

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
}
