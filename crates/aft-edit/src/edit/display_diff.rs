//! Private mutation input for a service route that requested a harness card.
//! The caller gets the same observed post-format contents as the native diff,
//! not the speculative pre-format contents of an earlier preview.

use serde_json::Value;
use std::cell::RefCell;

thread_local! {
    static ACTIVE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

struct Capture {
    preview: bool,
    input: Option<Input>,
}

pub struct Input {
    pub diff: Option<Value>,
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

pub(super) fn active() -> bool {
    ACTIVE.with(|active| active.borrow().is_some())
}

pub(super) fn record(info: &Value, before: &str, after: &str, patch: Option<&str>) {
    ACTIVE.with(|active| {
        let mut active = active.borrow_mut();
        let Some(capture) = active.as_mut() else {
            return;
        };
        // Do not copy the before/after texts if the native reply carries them.
        let diff = if patch.is_none() {
            Some(serde_json::json!({"additions": info["additions"], "deletions": info["deletions"], "truncated": true}))
        } else {
            (info.get("before").is_none() && info["truncated"] != true).then(|| {
            super::diff_info_from_counts(before, after, info["additions"].as_u64().unwrap_or(0) as usize, info["deletions"].as_u64().unwrap_or(0) as usize, true)
            })
        };
        // The separate preview reserves two copies of the patch. Reuse the
        // mutation's rendering if it would have fit that existing allowance.
        let truncated = diff.as_ref().unwrap_or(info)["truncated"] == true;
        let preview = patch.filter(|text| capture.preview && truncated && text.len() <= super::DIFF_RESPONSE_BUDGET / 2).map(str::to_owned);
        capture.input = Some(Input { diff, preview });
    });
}
