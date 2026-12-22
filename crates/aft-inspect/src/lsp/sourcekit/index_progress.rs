use std::path::Path;

use serde_json::Value;

use crate::lsp::analysis_progress::{AnalysisProgressShadow, Transition};
use crate::lsp::position::uri_to_path;

#[derive(Default)]
pub(in crate::lsp) struct IndexProgress {
    progress: AnalysisProgressShadow,
    latest_change: u64,
    synchronization: Synchronization,
    synchronizing: Option<u64>,
    synchronized: Option<(u64, u64)>,
    legacy_report: Option<LegacyReport>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::lsp) struct LegacyWait {
    change: u64,
    progress: u64,
    crossed_edit: bool,
}

#[derive(Clone, Copy)]
struct LegacyReport {
    wait: LegacyWait,
    refresh_floor: Option<u64>,
}

#[derive(Default, PartialEq, Eq)]
enum Synchronization {
    #[default]
    NotTried,
    Tried,
    Unsupported,
}

impl IndexProgress {
    pub(in crate::lsp) fn record(
        &mut self,
        token: &Value,
        transition: Transition,
        order: u64,
    ) -> bool {
        let previous_end = self.progress.last_completion;
        if order > self.progress.last_transition {
            self.progress.record(token.to_string(), transition, order);
        }
        self.progress.last_completion != previous_end
    }

    pub(in crate::lsp) fn recover(&mut self, progress: AnalysisProgressShadow) {
        if progress.last_transition > self.progress.last_transition {
            self.progress = progress;
        }
    }

    pub(in crate::lsp) fn note_change(&mut self, order: u64) {
        self.latest_change = order;
    }

    pub(in crate::lsp) fn begin_synchronization(&mut self) -> Option<u64> {
        if self.latest_change == 0
            || self.synchronization == Synchronization::Unsupported
            || self.synchronizing == Some(self.latest_change)
            || self.synchronized_floor().is_some()
            || self.certificate().is_some_and(|order| order != 0)
        {
            return None;
        }
        self.synchronization = Synchronization::Tried;
        self.synchronizing = Some(self.latest_change);
        Some(self.latest_change)
    }

    pub(in crate::lsp) fn end_synchronization(&mut self, change: u64) {
        if self.synchronizing == Some(change) {
            self.synchronizing = None;
        }
    }

    pub(in crate::lsp) fn synchronization_unsupported(&mut self) {
        self.synchronization = Synchronization::Unsupported;
    }

    pub(in crate::lsp) fn finish_synchronization(&mut self, change: u64, order: u64) -> bool {
        if self.latest_change != change || self.synchronized_floor().is_some() {
            return false;
        }
        self.synchronized = Some((change, order));
        true
    }

    pub(in crate::lsp) fn synchronized_floor(&self) -> Option<u64> {
        self.synchronized
            .filter(|(change, _)| *change == self.latest_change)
            .map(|(_, order)| order)
    }

    pub(in crate::lsp) fn completed_index_floor(&self) -> Option<u64> {
        // An older cycle's end can't cover an edit made after that cycle began.
        (!self.progress.tokens.running()
            && self.progress.completed_cycle_start > self.latest_change)
            .then_some(self.progress.last_completion)
    }

    fn legacy_wait_stamp(&self) -> Option<LegacyWait> {
        let change = self.latest_change;
        let progress = self.progress.last_transition;
        // An older cycle may end after the edit without starting a second
        // cycle. Treat its end as settled, not as proof that it saw the edit.
        let crossed_edit =
            self.progress.last_completion > change && self.progress.completed_cycle_start <= change;
        (self.synchronization == Synchronization::Unsupported
            && change != 0
            && !self.progress.tokens.running()
            && (progress < change || crossed_edit))
            .then_some(LegacyWait {
                change,
                progress,
                crossed_edit,
            })
    }

    pub(in crate::lsp) fn legacy_wait(&self) -> Option<LegacyWait> {
        if self.certificate().is_some() {
            return None;
        }
        self.legacy_wait_stamp()
    }

    pub(in crate::lsp) fn finish_legacy_wait(
        &mut self,
        wait: LegacyWait,
        order: u64,
    ) -> Option<bool> {
        if self.legacy_wait() != Some(wait) {
            return None;
        }
        self.legacy_report = Some(LegacyReport {
            wait,
            refresh_floor: wait.crossed_edit.then_some(order),
        });
        Some(wait.crossed_edit)
    }

    fn current_legacy_report(&self) -> Option<LegacyReport> {
        self.legacy_report
            .filter(|report| self.legacy_wait_stamp() == Some(report.wait))
    }

    pub(in crate::lsp) fn legacy_refresh_floor(&self) -> Option<u64> {
        self.current_legacy_report()?.refresh_floor
    }

    pub(in crate::lsp) fn legacy_edit_floor(&self) -> Option<u64> {
        // A quiet server without synchronization may reuse the ordinary
        // diagnostic path, but only for reports requested after the edit.
        self.legacy_wait_stamp()
            .filter(|wait| !wait.crossed_edit)
            .map(|wait| wait.change)
    }

    pub(in crate::lsp) fn certificate(&self) -> Option<u64> {
        if self.progress.tokens.running() {
            return None;
        }
        if let Some(order) = self.synchronized_floor() {
            return Some(order.max(self.progress.last_completion));
        }
        if let Some(report) = self.current_legacy_report() {
            return Some(report.refresh_floor.unwrap_or(report.wait.change));
        }
        if self.progress.last_start == 0 {
            // Method-not-found does not waive the initial wait for progress
            // after a Swift input changes.
            return (self.latest_change == 0 || self.synchronization == Synchronization::NotTried)
                .then_some(0);
        }
        self.completed_index_floor()
    }
}

pub(in crate::lsp) fn contains_swift_input(root: &Path, uri: &lsp_types::Uri) -> bool {
    uri_to_path(uri).is_some_and(|path| {
        path.extension().is_some_and(|ext| ext == "swift")
            && path.strip_prefix(root).is_ok_and(|relative| {
                !relative.starts_with(".build") && !relative.starts_with(".swiftpm")
            })
    })
}

pub(in crate::lsp) fn watched_swift_input(root: &Path, params: Option<&Value>) -> bool {
    params
        .and_then(|params| params["changes"].as_array())
        .is_some_and(|changes| {
            changes.iter().any(|change| {
                change["uri"]
                    .as_str()
                    .and_then(|uri| uri.parse().ok())
                    .is_some_and(|uri| contains_swift_input(root, &uri))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sourcekit_index_end_of_older_cycle_does_not_cover_later_edit() {
        use Transition::*;
        let token = Value::String("indexing.fixture".into());
        let mut index = IndexProgress::default();
        index.record(&token, Announce, 1);
        index.note_change(2);
        index.record(&token, Begin, 3);
        assert!(index.record(&token, End, 4));
        assert_eq!(index.certificate(), None);

        index.record(&token, Begin, 5);
        assert_eq!(index.certificate(), None);
        assert!(index.record(&token, End, 6));
        assert_eq!(index.certificate(), Some(6));
    }

    #[test]
    fn sourcekit_synchronization_covers_only_the_input_seen_before_the_request() {
        let mut index = IndexProgress::default();
        index.note_change(4);
        assert_eq!(index.begin_synchronization(), Some(4));
        assert_eq!(index.begin_synchronization(), None);
        assert_eq!(index.certificate(), None);
        index.note_change(6);
        index.end_synchronization(4);
        assert!(!index.finish_synchronization(4, 8));
        assert_eq!(index.certificate(), None);

        assert_eq!(index.begin_synchronization(), Some(6));
        index.end_synchronization(6);
        assert!(index.finish_synchronization(6, 9));
        assert_eq!(index.certificate(), Some(9));
    }

    #[test]
    fn sourcekit_legacy_reports_wait_even_without_previous_index_progress() {
        let mut index = IndexProgress::default();
        assert_eq!(index.certificate(), Some(0));

        index.note_change(1);
        assert_eq!(index.begin_synchronization(), Some(1));
        index.end_synchronization(1);
        index.synchronization_unsupported();
        let wait = index.legacy_wait().unwrap();
        assert_eq!(wait.change, 1);
        assert_eq!(index.certificate(), None);

        assert_eq!(index.finish_legacy_wait(wait, 2), Some(false));
        assert_eq!(index.certificate(), Some(1));
        index.note_change(2);
        assert_eq!(index.legacy_wait().map(|wait| wait.change), Some(2));
        assert_eq!(index.begin_synchronization(), None);
    }

    #[test]
    fn sourcekit_legacy_reports_wait_for_progress_once_it_begins() {
        use Transition::*;
        let token = Value::String("indexing.fixture".into());
        let mut index = IndexProgress::default();
        index.record(&token, Begin, 1);
        index.record(&token, End, 2);
        index.note_change(3);
        assert_eq!(index.begin_synchronization(), Some(3));
        index.end_synchronization(3);
        index.synchronization_unsupported();
        let wait = index.legacy_wait().unwrap();
        assert_eq!(wait.change, 3);
        assert_eq!(index.finish_legacy_wait(wait, 4), Some(false));
        assert_eq!(index.certificate(), Some(3));
        assert_eq!(index.begin_synchronization(), None);

        index.record(&token, Begin, 4);
        assert_eq!(index.certificate(), None);
        assert_eq!(index.finish_legacy_wait(wait, 4), None);
        index.record(&token, End, 5);
        assert_eq!(index.certificate(), Some(5));
    }

    #[test]
    fn sourcekit_legacy_crossing_grace_requires_the_same_edit_and_progress() {
        use Transition::*;
        let token = Value::String("indexing.fixture".into());
        let mut index = IndexProgress::default();
        index.synchronization_unsupported();
        index.record(&token, Begin, 1);
        index.note_change(2);
        assert!(index.legacy_wait().is_none());
        index.record(&token, End, 3);
        let crossing = index.legacy_wait().unwrap();
        assert_eq!(index.certificate(), None);

        index.note_change(4);
        assert_eq!(index.finish_legacy_wait(crossing, 5), None);
        let quiet = index.legacy_wait().unwrap();
        index.record(&token, Begin, 6);
        index.record(&token, End, 7);
        assert_eq!(index.finish_legacy_wait(quiet, 8), None);
        assert_eq!(index.certificate(), Some(7));
        assert_eq!(index.legacy_refresh_floor(), None);
    }
}
