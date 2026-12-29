//! Carry a preview's observed file into a later, independently scheduled write.

use crate::edit::{mutation::Version, EditObservation};
use crate::protocol::Response;
use std::{
    cell::RefCell,
    fmt::{self, Write},
    path::{Path, PathBuf},
};

const DIFF_LIMIT: usize = 256 * 1024;
const TRUNCATED: &str = "\n... (diff truncated)";

#[derive(Clone)]
pub struct Baseline(PathBuf, Version);

enum Stage {
    Preview(Option<Baseline>),
    Approved(Baseline),
}

thread_local! {
    static STAGE: RefCell<Option<Stage>> = const { RefCell::new(None) };
}

struct Restore(Option<Stage>);

impl Drop for Restore {
    fn drop(&mut self) {
        STAGE.replace(self.0.take());
    }
}

pub fn capture<T>(run: impl FnOnce() -> T) -> (T, Option<Baseline>) {
    let _restore = Restore(STAGE.replace(Some(Stage::Preview(None))));
    let result = run();
    let Some(Stage::Preview(baseline)) = STAGE.take() else {
        unreachable!()
    };
    (result, baseline)
}

pub fn approved<T>(baseline: Baseline, run: impl FnOnce() -> T) -> T {
    let _restore = Restore(STAGE.replace(Some(Stage::Approved(baseline))));
    run()
}

impl Baseline {
    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn check(&self, request_id: &str) -> Result<(), Response> {
        self.1
            .check(&self.0)
            .map_err(|error| Response::error(request_id, error.code(), error.to_string()))
    }
}

/// Compare the file the handler actually opened, not a separate read before
/// dispatch. The handler's existing guarded write checks that same observation.
pub(super) fn observe(
    request_id: &str,
    path: &Path,
    observed: &EditObservation,
) -> Result<(), Response> {
    STAGE.with_borrow_mut(|stage| match stage {
        Some(Stage::Preview(saved)) => {
            *saved = Some(Baseline(path.to_owned(), observed.seen().clone()));
            Ok(())
        }
        Some(Stage::Approved(Baseline(approved_path, approved_version)))
            if approved_path != path || approved_version != observed.seen() =>
        {
            let error = crate::edit::mutation::changed_since_read(path);
            Err(Response::error(request_id, error.code(), error.to_string()))
        }
        _ => Ok(()),
    })
}

pub(super) fn attach_preview_diff(
    result: &mut serde_json::Value,
    params: &serde_json::Value,
    file: &str,
    before: &str,
    after: &str,
) {
    if !STAGE.with_borrow(|stage| matches!(stage, Some(Stage::Preview(_)))) {
        crate::edit::attach_preview_diff(result, params, file, before, after);
        return;
    }
    // Permission questions carry a single diff. Ordinary tool responses have a
    // shared budget for multiple copies and omit the entire diff at that limit.
    let mut diff = DiffPrefix(String::new());
    let rendered = if before == after {
        write!(diff, "--- {file}\n+++ {file}\n")
    } else {
        write!(
            diff,
            "{}",
            crate::edit::construct_diff(before, after)
                .unified_diff()
                .header(file, file)
        )
    };
    if rendered.is_err() {
        diff.0
            .truncate(diff.0.floor_char_boundary(DIFF_LIMIT - TRUNCATED.len()));
        diff.0.push_str(TRUNCATED);
    }
    result["preview_diff"] = serde_json::Value::String(diff.0);
}

struct DiffPrefix(String);

impl fmt::Write for DiffPrefix {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let remaining = DIFF_LIMIT - self.0.len();
        if text.len() <= remaining {
            self.0.push_str(text);
            Ok(())
        } else {
            self.0
                .push_str(&text[..text.floor_char_boundary(remaining)]);
            Err(fmt::Error)
        }
    }
}
