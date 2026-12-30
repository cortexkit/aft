//! Optional display facts for a synchronous handler invocation. The slot is
//! owned by the daemon capture, not by the request or the serialized response.

pub use crate::commands::{
    bash_kill::capture::BashKillFacts, bash_status::capture::BashStatusFacts,
    bash_watch::capture::BashWatchFacts, glob::capture::GlobFacts, grep::capture::GrepFacts,
    outline::capture::OutlineFacts, read::capture::ReadFacts,
    semantic_search::entry::capture::SearchFacts, zoom::capture::ZoomFacts,
};
use std::{cell::RefCell, marker::PhantomData, rc::Rc, sync::Arc};

mod file_path;
pub use file_path::{display_file_path, native_path};

/// Add the optional display claim only after the list itself fits.
pub fn fit_whole_output(
    detail: &mut serde_json::Map<String, serde_json::Value>,
    bytes: usize,
    limit: usize,
) {
    if limit.saturating_sub(bytes) >= br#",\"wholeOutput\":true"#.len() {
        detail.insert("wholeOutput".into(), serde_json::Value::Bool(true));
    }
}

pub(crate) fn has_read_disclosures(response: &crate::protocol::Response) -> bool {
    let data = &response.data;
    data.get("closed_paths_left_out").is_some()
        || data["skipped_denied"].as_u64().unwrap_or(0) > 0
        || ["skipped_files", "gaps"].into_iter().any(|key| {
            data[key]
                .as_array()
                .is_some_and(|entries| !entries.is_empty())
        })
}

pub enum Facts {
    Read(ReadFacts),
    Grep(GrepFacts),
    Search(SearchFacts),
    Glob(GlobFacts),
    Outline(OutlineFacts),
    Zoom(ZoomFacts),
    BashStatus(BashStatusFacts),
    BashWatch(BashWatchFacts),
    BashKill(BashKillFacts),
}

#[derive(Clone)]
pub struct Slot {
    facts: Arc<parking_lot::Mutex<Option<Facts>>>,
    detail_limit: usize,
}

impl Slot {
    pub fn new(detail_limit: usize) -> Self {
        Self {
            facts: Arc::new(parking_lot::Mutex::new(None)),
            detail_limit,
        }
    }

    pub fn detail_limit(&self) -> usize {
        self.detail_limit
    }

    pub fn store(&self, facts: Facts) {
        *self.facts.lock() = Some(facts);
    }

    /// Stores the facts `build` returns. Display facts are optional: a builder
    /// that panics leaves the slot empty, so the call publishes no record and
    /// its reply is unchanged.
    pub fn store_with(&self, tool: &'static str, build: impl FnOnce() -> Option<Facts>) {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)) {
            Ok(Some(facts)) => self.store(facts),
            Ok(None) => {}
            Err(_) => log::warn!("tool display facts dropped tool={tool}"),
        }
    }

    pub fn take(&self) -> Option<Facts> {
        self.facts.lock().take()
    }

    pub(crate) fn finish_grep_output(&self, response: &crate::protocol::Response) {
        // The I/O and policy wrappers can disclose unread files after grep
        // has captured the rows. Their notes must keep the reply visible.
        if let Some(Facts::Grep(facts)) = self.facts.lock().as_mut() {
            facts.whole_output &= response.success
                && response.data["complete"] == true
                && response.data["matches_list_envelope"]["reason"].is_null()
                && !has_read_disclosures(response);
        }
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<Slot>> = const { RefCell::new(None) };
}

/// A nested invocation with no slot cannot write into its caller's capture.
pub fn enter(slot: Option<Slot>) -> Guard {
    Guard(ACTIVE.with(|active| active.replace(slot)), PhantomData)
}

pub fn current() -> Option<Slot> {
    ACTIVE.with(|active| active.borrow().clone())
}

/// The guard must restore the slot on the same thread that installed it.
pub struct Guard(Option<Slot>, PhantomData<Rc<()>>);

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.replace(self.0.take()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_inactive_nested_call_cannot_overwrite_and_guard_restores_outer_slot() {
        assert!(current().is_none());
        let slot = Slot::new(768);
        {
            let _guard = enter(Some(slot.clone()));
            let producer = current().unwrap();
            assert_eq!(producer.detail_limit(), 768);
            {
                let _guard = enter(None);
                assert!(current().is_none());
            }
            assert!(Arc::ptr_eq(&current().unwrap().facts, &slot.facts));
        }
        assert!(current().is_none());
        assert!(slot.take().is_none());
    }

    #[test]
    fn capture_panicking_builder_leaves_the_slot_empty_without_unwinding() {
        let slot = Slot::new(64);
        slot.store_with("read", || panic!("display facts builder failed"));
        assert!(slot.take().is_none());
    }
}
