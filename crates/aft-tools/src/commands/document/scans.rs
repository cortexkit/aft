use std::cell::Cell;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aft_documents::process::ScanInput;
use aft_documents::{DocumentReader, DocumentText, Format, PartKind, PartSource};
use aft_index::synapse_embed::scan_page_model;
use aft_store::ContentKey;
use serde_json::{json, Value};

use super::{bounded_label, resolve_base, Input, Mode, Outcome};

#[path = "page_model.rs"]
mod page_model;

const PAGES_PER_OPEN: usize = 5;
const MAX_DISPLAY_SCAN_NOTE_BYTES: usize = crate::tool_output::LIST_BODY_BYTES / 4;
const LINES_CHANGED: &str =
    "Scan text changed the line numbers. Use the line numbers in this answer.";
const RECENT_LAYOUTS: usize = 256;
static LAYOUTS: Mutex<VecDeque<(ContentKey, ContentKey, ContentKey)>> = Mutex::new(VecDeque::new());

fn layout_changed(session: &str, content: ContentKey, text: &DocumentText) -> bool {
    let session = ContentKey::of(session.as_bytes());
    let layout = ContentKey::of(text.text.as_bytes());
    let mut layouts = LAYOUTS.lock().unwrap();
    let old = layouts
        .iter()
        .position(|&(owner, file, _)| owner == session && file == content)
        .and_then(|index| layouts.remove(index));
    if layouts.len() == RECENT_LAYOUTS {
        layouts.pop_front();
    }
    // Keep only digests, not the document or any of its words. Idle work can
    // advance the layout between calls without changing the opened file.
    layouts.push_back((session, content, layout));
    old.is_some_and(|(_, _, last)| last != layout)
}

thread_local! {
    // A zoom with several files still has one page budget. Ordinary reads
    // create their scope around the one document they opened.
    static REMAINING: Cell<usize> = const { Cell::new(0) };
}

pub(in crate::commands) fn with_budget<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            REMAINING.set(self.0);
        }
    }
    let _restore = Restore(REMAINING.replace(PAGES_PER_OPEN));
    page_model::with_budget(run)
}

#[derive(Default)]
pub(in crate::commands) struct Notice {
    changed: bool,
    pending: HashSet<u32>,
    inserted: Vec<(usize, usize)>,
    unavailable: Option<aft_documents::process::ScanUnavailable>,
    model: page_model::Notice,
}

impl Notice {
    #[cfg(test)]
    pub fn waiting_for(page: u32) -> Self {
        Self {
            pending: HashSet::from([page]),
            ..Self::default()
        }
    }

    /// Whether a page that was asked for isn't read yet.
    pub fn waits(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn unavailable_message(&self) -> Option<&'static str> {
        self.unavailable.map(|reason| reason.message())
    }

    pub fn range(&self, mut start: usize, mut end: usize) -> (usize, usize) {
        // A request for just the one-line placeholder on a scan should return
        // its new text, not the same placeholder with a different label.
        let (old_start, old_end) = (start, end);
        for &(after, count) in &self.inserted {
            if old_start > after {
                start = start.saturating_add(count);
            }
            if old_end >= after {
                end = end.saturating_add(count);
            }
        }
        self.model.range(start, end)
    }

    pub fn append(&self, value: &mut Value, field: &str, doc: &DocumentText) {
        self.append_model(value, field);
        if self.changed {
            value["document_scan_lines_changed"] = json!(true);
            append(value, field, LINES_CHANGED);
        }
        if let Some(reason) = self.unavailable_message() {
            append(value, field, reason);
        }
        if self.pending.is_empty() {
            return;
        }
        let mut pending = String::new();
        let mut pages = Vec::new();
        for page in doc
            .scan_candidates()
            .filter(|p| self.pending.contains(&p.number))
        {
            let label = bounded_label(page.label, 128);
            let row = format!("{label} (lines {}-{})", page.first_line, page.last_line);
            if pending.len() + row.len() > MAX_DISPLAY_SCAN_NOTE_BYTES {
                break;
            }
            if !pending.is_empty() {
                pending.push_str("; ");
            }
            pending.push_str(&row);
            pages.push(
                json!({"page":page.number,"first_line":page.first_line,"end_line":page.last_line}),
            );
        }
        let reported = pages.len();
        if reported < self.pending.len() {
            pending.push_str(&format!("; and {} more", self.pending.len() - reported));
            value["document_scan_pages_list_envelope"] =
                json!(aft_index::list_surfaces::read::scan_pages_envelope(
                    reported,
                    self.pending.len(),
                    field != "content",
                ));
        }
        append(value, field, &format!("Scans not read yet: {pending}."));
        value["document_scan_pages_pending"] = json!(self.pending.len());
        value["document_scan_pages"] = json!(pages);
        value["complete"] = json!(false);
    }

    pub fn append_model(&self, value: &mut Value, field: &str) {
        self.model.append(value, field);
    }
}

fn insertions(before: &DocumentText, after: &DocumentText) -> Vec<(usize, usize)> {
    fn pages(doc: &DocumentText) -> impl Iterator<Item = (usize, bool)> + '_ {
        doc.parts
            .iter()
            .filter(|part| part.kind == PartKind::Page)
            .map(|part| {
                (
                    part.first_line as usize,
                    part.source == Some(PartSource::Scan),
                )
            })
            .chain(std::iter::once((doc.text.lines().count() + 1, false)))
    }
    let mut both = pages(before).zip(pages(after)).peekable();
    let mut inserted = Vec::new();
    while let Some(((old, was_scan), (new, is_scan))) = both.next() {
        if !was_scan && is_scan {
            if let Some(&((old_next, _), (new_next, _))) = both.peek() {
                let count = (new_next - new).saturating_sub(old_next - old);
                if count != 0 {
                    inserted.push((old, count));
                }
            }
        }
    }
    inserted
}

pub(in crate::commands) fn append(value: &mut Value, field: &str, note: &str) {
    let existing = value[field].as_str().filter(|text| !text.is_empty());
    value[field] = match existing {
        Some(text) => format!("{text}\n{note}").into(),
        None => note.into(),
    };
}

pub(in crate::commands) fn first_source_line(
    doc: &DocumentText,
    start: usize,
    end: usize,
) -> Option<usize> {
    if start > end {
        return None;
    }
    let mut pages = doc
        .parts
        .iter()
        .filter(|part| part.kind == PartKind::Page)
        .peekable();
    while let Some(page) = pages.next() {
        let first = page.first_line as usize;
        if first > end {
            break;
        }
        if page.source == Some(PartSource::Scan)
            && pages
                .peek()
                .is_none_or(|next| next.first_line as usize > start)
        {
            return Some(first.max(start));
        }
    }
    None
}

impl Input {
    pub(in crate::commands) fn resolve_open(
        self,
        cache: &Path,
        _model_storage: &Path,
        deadline: Instant,
        enabled: bool,
        session: &str,
        page_engine: Option<std::path::PathBuf>,
        select: impl FnOnce(&DocumentText, &BTreeSet<u32>) -> Vec<u32>,
    ) -> (Outcome, Notice) {
        let mode = Mode::Read(deadline);
        if !enabled
            || !aft_documents::SCANS_SUPPORTED
            || !self.format.supports_scans()
            || self.oversized
        {
            return (self.resolve(cache, mode), Notice::default());
        }
        let page_engine = page_engine.filter(|_| self.format == Format::Pdf);
        let content = ContentKey::of(&self.bytes);
        let outcome = resolve_base(cache, self.format, content, mode, || self.bytes.clone());
        let Outcome::Text(native) = outcome else {
            return (outcome, Notice::default());
        };
        if native.scan_candidates().next().is_none() {
            return (Outcome::Text(native), Notice::default());
        }
        let reader = DocumentReader::global();
        let (first, retry) = reader.with_saved_scans_for_open(cache, content, Arc::clone(&native));
        let pages = select(&first, &retry);
        let mut text = Arc::clone(&first);
        let mut unavailable = None;
        let mut refused = HashSet::new();
        let needs_simple: HashSet<_> = first
            .scan_candidates()
            .map(|candidate| candidate.number)
            .chain(retry)
            .collect();
        let mut opened = Vec::new();
        for &page in &pages {
            if Instant::now() >= deadline || REMAINING.get() == 0 {
                break;
            }
            if !needs_simple.contains(&page) && page_engine.is_none() {
                continue;
            }
            REMAINING.set(REMAINING.get() - 1);
            opened.push(page);
            if !needs_simple.contains(&page) {
                continue;
            }
            if let Some(updated) = reader.read_scan(ScanInput {
                root: cache,
                content,
                bytes: &self.bytes,
                base: Arc::clone(&native),
                page,
                idle: false,
                deadline,
                #[cfg(any(target_os = "linux", windows))]
                prepare: aft_index::scan_models::prepare,
                #[cfg(any(target_os = "linux", windows))]
                model_storage: _model_storage,
            }) {
                text = updated;
            } else if let Some(reason) = reader.scan_unavailable(cache, self.format, content, page)
            {
                unavailable = Some(reason);
                refused.insert(page);
            }
        }
        let before_model = Arc::clone(&text);
        let mut model = page_model::Notice::default();
        if let Some(connection) = page_engine {
            let candidates: HashSet<_> = text
                .scan_open_candidates()
                .map(|candidate| candidate.number)
                .collect();
            let pdf = Arc::new(self.bytes);
            for page in opened.into_iter().filter(|page| candidates.contains(page)) {
                let result = scan_page_model::open(
                    scan_page_model::OpenPage {
                        cache: cache.to_owned(),
                        connection: connection.clone(),
                        content,
                        base: Arc::clone(&native),
                        pdf: Arc::clone(&pdf),
                        number: page,
                        session: ContentKey::of(session.as_bytes()),
                        #[cfg(any(target_os = "linux", windows))]
                        model_storage: _model_storage.to_owned(),
                    },
                    page_model::deadline(deadline),
                );
                if result.saved {
                    text = reader.with_saved_scans(cache, content, Arc::clone(&native));
                }
                model.add(result);
            }
            model.compare(&before_model, &text);
        }
        let wanted: HashSet<_> = pages.into_iter().collect();
        let pending = text
            .scan_candidates()
            .filter_map(|p| {
                (wanted.contains(&p.number) && !refused.contains(&p.number)).then_some(p.number)
            })
            .collect();
        let changed_between_calls = layout_changed(session, content, &text);
        let inserted = if Arc::ptr_eq(&before_model, &first) {
            Vec::new()
        } else {
            insertions(&first, &before_model)
        };
        let changed = changed_between_calls || !inserted.is_empty() || model.lines_changed();
        (
            Outcome::Text(text),
            Notice {
                changed,
                pending,
                inserted,
                unavailable,
                model,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_documents::{Locator, TextBuilder};

    #[test]
    fn document_scan_download_failure_is_not_reported_as_pending() {
        use aft_documents::process::ScanUnavailable;

        let doc = TextBuilder::new(1_000).finish(Format::Pdf, None);
        for (reason, sentence) in [
            (ScanUnavailable::Network, "AFT couldn't download what it needs to read scans. Check the network connection or proxy settings."),
            (ScanUnavailable::ForeignRuntime, "Reading scans needs AFT's own ONNX Runtime, but ORT_DYLIB_PATH names another one."),
        ] {
            let notice = Notice { unavailable: Some(reason), ..Notice::default() };
            let mut reply = json!({});
            notice.append(&mut reply, "content", &doc);
            assert_eq!(reply["content"], sentence);
            assert!(reply.get("document_scan_pages_pending").is_none());
            assert!(!notice.waits());
        }
    }

    #[test]
    fn document_scan_layout_changes_once_per_session_and_content() {
        let content = ContentKey::of(b"unique scan layout fixture");
        let mut builder = TextBuilder::new(1_000);
        builder.begin(
            PartKind::Page,
            "page 1",
            None,
            1,
            Locator::Page { number: 1 },
        );
        let before = builder.finish(Format::Pdf, None);
        let mut after = before.clone();
        after.parts[0].source = Some(PartSource::Scan);
        after.text.push_str("Recognized words\n");

        assert!(!layout_changed("a", content, &before));
        assert!(layout_changed("a", content, &after));
        assert!(!layout_changed("a", content, &after));
        assert!(!layout_changed("b", content, &after));
        assert_eq!(first_source_line(&after, 2, 2), Some(2));
        assert_eq!(first_source_line(&before, 2, 2), None);
        let notice = Notice {
            inserted: insertions(&before, &after),
            ..Notice::default()
        };
        assert_eq!(notice.range(1, 1), (1, 2));
        assert_eq!(notice.range(2, 4), (3, 5));
    }
}
