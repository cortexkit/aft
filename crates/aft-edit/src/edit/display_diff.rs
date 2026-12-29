//! Private mutation input for a service route that requested a harness card.
//! The caller gets the same observed post-format contents as the native diff,
//! not the speculative pre-format contents of an earlier preview.

use std::cell::RefCell;

thread_local! {
    static ACTIVE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

struct Capture {
    preview: bool,
    input: Option<Input>,
}

pub struct Input {
    pub diff: serde_json::Value,
    pub preview: Option<String>,
}

pub struct Guard(Option<Capture>);

pub fn capture(preview: bool) -> Guard {
    Guard(ACTIVE.replace(Some(Capture {
        preview,
        input: None,
    })))
}

impl Guard {
    pub fn take(&self) -> Option<Input> {
        ACTIVE.with(|active| active.borrow_mut().as_mut()?.input.take())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.replace(self.0.take());
    }
}

pub(super) fn record(file: &str, before: &str, after: &str) {
    ACTIVE.with(|active| {
        let mut active = active.borrow_mut();
        let Some(capture) = active.as_mut() else {
            return;
        };
        let diff = super::compute_diff_info(before, after);
        // A full pair is copied only up to the native full-diff ceiling. For
        // anything bigger, render the already-bounded native preview in place.
        let preview = if capture.preview && diff["truncated"] == true {
            super::DiffBudget::new(1).render(file, before, after)
        } else {
            None
        };
        capture.input = Some(Input { diff, preview });
    });
}
