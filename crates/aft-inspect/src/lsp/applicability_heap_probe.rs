use super::*;
use crate::test_allocations::live_bytes;

impl ApplicabilityCache {
    pub(in crate::lsp) fn measure_retained_heap(self) -> usize {
        assert_eq!(self.entries.lock().len(), 1);
        let before = live_bytes();
        drop(self);
        before.checked_sub(live_bytes()).unwrap()
    }
}
