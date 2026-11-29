use super::DiffBudget;

pub mod bash {
    pub use super::super::bash::{
        find_bash, reported_line, run_bash, with_runner, CheckOutcome, Runner, CHECK_TIMEOUT,
        SYNTAX_ERROR_STATUS,
    };
}

pub mod swift {
    #[cfg(unix)]
    pub use super::super::swift::run_swiftc_for_test;
    pub use super::super::swift::{
        cached_lookup, parse_outcome, parse_with_lookup, run_command, with_runner, LookupOutcome,
        ParseOutcome, Runner, BROKEN, TUPLE,
    };
}

pub fn diff_budget_remaining(budget: &DiffBudget) -> usize {
    budget.remaining
}

pub fn set_diff_budget_remaining(budget: &mut DiffBudget, remaining: usize) {
    budget.remaining = remaining;
}

pub fn diff_budget_omitted(budget: &DiffBudget) -> bool {
    budget.omitted
}

pub struct BoundedDiffText(super::BoundedDiffText);

impl BoundedDiffText {
    pub fn new(limit: usize) -> Self {
        Self(super::BoundedDiffText {
            text: String::new(),
            limit,
        })
    }

    pub fn text(&self) -> &String {
        &self.0.text
    }
}

impl std::fmt::Write for BoundedDiffText {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        std::fmt::Write::write_str(&mut self.0, text)
    }
}

pub mod edit {
    use std::cell::RefCell;
    use std::thread::LocalKey;
    use std::time::Duration;

    fn with_slot<T: 'static, R>(
        key: &'static LocalKey<RefCell<Option<T>>>,
        value: T,
        run: impl FnOnce() -> R,
    ) -> (R, Option<T>) {
        struct Restore<'a, T>(&'a RefCell<Option<T>>, Option<T>);

        impl<T> Drop for Restore<'_, T> {
            fn drop(&mut self) {
                self.0.replace(self.1.take());
            }
        }

        key.with(|slot| {
            let _restore = Restore(slot, slot.replace(Some(value)));
            let result = run();
            (result, slot.take())
        })
    }

    pub fn capture_reported_files_for_test<R>(
        run: impl FnOnce() -> R,
    ) -> (R, Vec<(String, &'static str)>) {
        let (result, files) = with_slot(&crate::edit::REPORTED_FILES, Vec::new(), run);
        (result, files.unwrap())
    }

    pub fn measure_batch_syntax_hold_for_test<R>(run: impl FnOnce() -> R) -> (R, Vec<Duration>) {
        let (result, times) = with_slot(&crate::edit::BATCH_SYNTAX_HOLD_TIMES, Vec::new(), run);
        (result, times.unwrap())
    }

    pub fn with_before_syntax_rollback_for_test<R>(
        hook: impl FnOnce() + 'static,
        run: impl FnOnce() -> R,
    ) -> R {
        with_slot(&crate::edit::BEFORE_SYNTAX_ROLLBACK, Box::new(hook), run).0
    }

    pub fn file_reporter_registered() -> bool {
        crate::edit::file_reporter_registered()
    }

    pub use crate::edit::{
        A03_DIFF_CONSTRUCTIONS, A03_LINE_INDEX_PASSES, FORCE_MODE_RESTORE_FAILURE,
        LINE_OFFSET_BYTES_SCANNED,
    };
}
