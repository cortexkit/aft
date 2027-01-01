use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use aft_documents::{DocumentText, PartKind};
use aft_index::synapse_embed::scan_page_model::Outcome;
use serde_json::{json, Value};

thread_local! {
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub(super) fn with_budget<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DEADLINE.set(self.0);
        }
    }
    let _restore = Restore(DEADLINE.replace(None));
    run()
}

pub(super) fn deadline(document: Instant) -> Instant {
    let model = DEADLINE
        .get()
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(10));
    DEADLINE.set(Some(model));
    model.min(document)
}

#[derive(Default)]
pub(super) struct Notice {
    pending: usize,
    checking_pages: usize,
    offer: Option<String>,
    changes: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)>,
}

impl Notice {
    pub(super) fn add(&mut self, result: Outcome) {
        self.pending += result.pending_tables;
        self.checking_pages += usize::from(result.checking);
        if self.offer.is_none() {
            self.offer = result.offer;
        }
    }

    pub(super) fn append(&self, value: &mut Value, field: &str) {
        if let Some(offer) = &self.offer {
            super::append(value, field, offer);
        }
        let pending = self.pending;
        let note = match (pending, self.checking_pages) {
            (0, 0) => None,
            (0, 1) => Some(
                "This page is still being checked for tables. Read it again for them.".to_owned(),
            ),
            (0, _) => Some(
                "These pages are still being checked for tables. Read them again for them."
                    .to_owned(),
            ),
            (1, _) => Some(
                "1 table on this page is still being read. Read the page again for it.".to_owned(),
            ),
            _ => Some(format!(
                "{pending} tables are still being read. Read the page again for them."
            )),
        };
        if let Some(note) = note {
            super::append(value, field, &note);
            value["complete"] = json!(false);
        }
    }

    pub(super) fn compare(&mut self, before: &DocumentText, after: &DocumentText) {
        if std::ptr::eq(before, after) {
            return;
        }
        fn starts(doc: &DocumentText) -> Vec<usize> {
            doc.parts
                .iter()
                .filter(|part| part.kind == PartKind::Page)
                .map(|part| part.first_line as usize)
                .chain(std::iter::once(doc.text.lines().count() + 1))
                .collect()
        }
        for (old, new) in starts(before).windows(2).zip(starts(after).windows(2)) {
            let (old, new) = (old[0]..old[1], new[0]..new[1]);
            if old.len() != new.len() {
                self.changes.push((old, new));
            }
        }
    }

    pub(super) fn lines_changed(&self) -> bool {
        !self.changes.is_empty()
    }

    pub(super) fn range(&self, start: usize, end: usize) -> (usize, usize) {
        let map = |line: usize, last| {
            let mut delta = 0;
            for (old, new) in &self.changes {
                if line < old.start {
                    break;
                }
                if old.contains(&line) {
                    return if last { new.end - 1 } else { new.start };
                }
                delta = new.end as isize - old.end as isize;
            }
            line.saturating_add_signed(delta)
        };
        (map(start, false), map(end, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_pending_announcement_preserves_the_simple_text() {
        let mut notice = Notice::default();
        let mut value = json!({"content":"original OCR", "complete":true});
        notice.append(&mut value, "content");
        assert_eq!(value, json!({"content":"original OCR", "complete":true}));
        notice.add(Outcome {
            pending_tables: 1,
            ..Default::default()
        });
        notice.append(&mut value, "content");
        assert_eq!(
            value["content"],
            "original OCR\n1 table on this page is still being read. Read the page again for it."
        );
        assert_eq!(value["complete"], false);
    }

    #[test]
    fn page_model_budget_is_shared_by_the_pages_of_one_open() {
        let document = Instant::now() + Duration::from_secs(60);
        with_budget(|| {
            let before = deadline(document);
            assert!(before < document);
            assert_eq!(before, deadline(document));
            assert_eq!(
                deadline(before - Duration::from_secs(1)),
                before - Duration::from_secs(1)
            );
        });
    }

    #[test]
    fn page_model_uses_a_generic_note_until_the_table_count_is_known() {
        let mut notice = Notice::default();
        for expected in [
            "This page is still being checked for tables. Read it again for them.",
            "These pages are still being checked for tables. Read them again for them.",
        ] {
            notice.add(Outcome {
                checking: true,
                ..Default::default()
            });
            let mut value = json!({"content":"original OCR", "complete":true});
            notice.append(&mut value, "content");
            assert_eq!(value["content"], format!("original OCR\n{expected}"));
            assert_eq!(value["complete"], false);
        }
    }
}
