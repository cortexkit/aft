use std::path::Path;

use serde_json::Value;

use crate::lsp::analysis_progress::{AnalysisProgressShadow, Transition};
use crate::lsp::position::uri_to_path;

#[derive(Default)]
pub(in crate::lsp) struct IndexProgress {
    progress: AnalysisProgressShadow,
    latest_change: u64,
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

    pub(in crate::lsp) fn certificate(&self) -> Option<u64> {
        // Older SourceKit versions need not emit indexing progress at all.
        if self.progress.last_start == 0 {
            return Some(0);
        }
        // An older cycle's end can't cover an edit made after that cycle began.
        (!self.progress.tokens.running()
            && self.progress.completed_cycle_start > self.latest_change)
            .then_some(self.progress.last_completion)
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
}
