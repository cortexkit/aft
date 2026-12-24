//! Counts how often each file's stored parse and resolution are decoded, for
//! tests. Only files under [`COUNTED`] are counted, so tests running at the
//! same time do not count each other's files.

use std::collections::BTreeMap;
use std::sync::Mutex;

pub(crate) const COUNTED: &str = "counted-decodes/";

/// How often each file's parse, and its resolution, were decoded.
static DECODES: Mutex<BTreeMap<String, (usize, usize)>> = Mutex::new(BTreeMap::new());

pub(super) fn parse(path: &str) {
    note(path, |(parses, _)| *parses += 1);
}

pub(super) fn resolution(path: &str) {
    note(path, |(_, resolutions)| *resolutions += 1);
}

fn note(path: &str, count: impl FnOnce(&mut (usize, usize))) {
    if path.starts_with(COUNTED) {
        count(DECODES.lock().unwrap().entry(path.to_string()).or_default());
    }
}

/// The counts since the last call.
pub(crate) fn take() -> BTreeMap<String, (usize, usize)> {
    std::mem::take(&mut *DECODES.lock().unwrap())
}
