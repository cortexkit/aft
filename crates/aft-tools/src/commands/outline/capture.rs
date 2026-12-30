//! The outline display page follows accepted renderer rows, not parse results or reply text.

use super::{
    include_tests_param, is_http_url, OutlineDirectoryNode, OutlineEntry, OutlineFileDiscovery,
    OutlineFileEntry, OutlineTableRow, RenderedOutline,
};
use crate::{capture::Facts, context::AppContext, protocol::RawRequest, protocol::Response};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    ops::Range,
    path::{Path, PathBuf},
};

pub struct OutlineFacts {
    pub project_path: Option<String>,
    pub target_count: usize,
    /// Symbols and files the reply listed, counted whether or not the bounded
    /// detail kept them: the row shows these totals.
    pub symbol_count: usize,
    pub file_count: usize,
    /// The call outlined one folder rather than files or a web page.
    pub folder: bool,
    pub complete: bool,
    pub cut_reasons: Vec<&'static str>,
    pub detail: Option<Value>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Page>> = const { RefCell::new(None) };
}

pub(super) struct Scope {
    slot: Option<crate::capture::Slot>,
    previous: Option<Page>,
}

impl Scope {
    pub(super) fn enter(ctx: &AppContext) -> Self {
        let slot = crate::capture::current();
        let page = slot
            .as_ref()
            .map(|slot| Page::new(ctx.config().project_root.clone(), slot.detail_limit()));
        Self {
            slot,
            previous: ACTIVE.replace(page),
        }
    }

    pub(super) fn finish(&self, response: &Response) {
        if let (Some(slot), Some(page)) = (&self.slot, ACTIVE.take()) {
            slot.store_with("outline", || Some(Facts::Outline(page.finish(response))));
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.replace(self.previous.take());
    }
}

fn active(f: impl FnOnce(&mut Page)) {
    ACTIVE.with_borrow_mut(|page| {
        if let Some(page) = page {
            f(page);
        }
    });
}

#[derive(Default)]
struct Target {
    label: Option<String>,
    requested: Value,
    files: Vec<Value>,
    admitted: bool,
    shown: usize,
    expected: usize,
    gap: bool,
    error: bool,
}

impl Target {
    fn status(&self) -> &'static str {
        let gap = self.gap || self.shown < self.expected;
        if self.shown != 0 && gap {
            "partial"
        } else if self.shown != 0 || (self.admitted && !gap) {
            "shown"
        } else if self.error {
            "error"
        } else {
            "skipped"
        }
    }
}

#[derive(Default)]
struct Cuts {
    rows: bool,
    bytes: bool,
    store: bool,
    time: bool,
}

struct Draft {
    index: usize,
    label: Option<String>,
    status: &'static str,
    bytes: usize,
    symbols: Vec<(usize, Value)>,
    more_members: usize,
    omitted: bool,
}

struct Accepted {
    index: usize,
    detail_index: Option<usize>,
    gap: bool,
    omitted: bool,
}

struct Page {
    root: Option<PathBuf>,
    limit: usize,
    remaining: usize,
    targets: Vec<Target>,
    count: usize,
    project_count: usize,
    project_path: Option<String>,
    revision: bool,
    cuts: Cuts,
    incomplete: bool,
    single_dir: bool,
    array_indices: Option<Vec<usize>>,
    index: usize,
    in_batch: bool,
    groups: Vec<(usize, Range<usize>, Range<usize>)>,
    draft: Option<Draft>,
    pending: Option<Draft>,
    accepted: Vec<Accepted>,
    omitted_results: bool,
    url_rendered_bytes: usize,
    symbol_count: usize,
    file_count: usize,
    more_files: usize,
    plain_single_file: bool,
}

// Reserve cut metadata and one separator per entry before visiting results.
// Escaped strings and integers use the same byte lengths in JSON and
// canonical JSON. Sorting keys cannot change those lengths.
const FRAME_BYTES: usize = b"{\"targets\":[],\"truncated\":true,\"omittedItems\":18446744073709551615,\"moreFiles\":18446744073709551615}".len();

fn json_bytes(value: &Value) -> usize {
    serde_json::to_vec(value)
        .expect("JSON values serialize")
        .len()
}

fn project_label(root: Option<&Path>, path: &Path) -> Option<String> {
    crate::capture::display_file_path(path, root?)
}

impl Page {
    fn new(root: Option<PathBuf>, limit: usize) -> Self {
        Self {
            root,
            limit,
            remaining: limit.saturating_sub(FRAME_BYTES),
            targets: Vec::new(),
            count: 0,
            project_count: 0,
            project_path: None,
            revision: false,
            cuts: Cuts::default(),
            incomplete: false,
            single_dir: false,
            array_indices: None,
            index: 0,
            in_batch: false,
            groups: Vec::new(),
            draft: None,
            pending: None,
            accepted: Vec::new(),
            omitted_results: false,
            url_rendered_bytes: 0,
            symbol_count: 0,
            file_count: 0,
            more_files: 0,
            plain_single_file: false,
        }
    }

    fn charge(&mut self, bytes: usize) -> bool {
        let Some(left) = self.remaining.checked_sub(bytes) else {
            return false;
        };
        self.remaining = left;
        true
    }

    fn targets(&mut self, count: usize, mode: &str, include_tests: bool, reference: Option<&str>) {
        self.count = count;
        self.revision = reference.is_some();
        let mut requested = json!({"mode":mode});
        if include_tests {
            requested["includeTests"] = json!(true);
        }
        if let Some(reference) = reference {
            if reference.len() > self.remaining {
                return;
            }
            requested["ref"] = json!(reference);
        }
        let bytes = json_bytes(&json!({"status":"skipped","requested":requested,"files":[]})) + 1;
        for _ in 0..count {
            if !self.charge(bytes) {
                break;
            }
            self.targets.push(Target {
                requested: requested.clone(),
                ..Target::default()
            });
        }
    }

    fn batch_index(&self, index: usize) -> usize {
        if self.single_dir {
            0
        } else if let Some(indices) = &self.array_indices {
            indices.get(index).copied().unwrap_or(self.count)
        } else {
            index
        }
    }

    fn label(&mut self, index: usize, label: Option<&str>) {
        let Some(target) = self.targets.get_mut(index) else {
            return;
        };
        target.admitted = true;
        if let Some(label) = label {
            if target.label.as_deref() == Some(label) {
                return;
            }
            if label.len() <= self.remaining {
                let bytes = json_bytes(&json!(label)) + b",\"target\":".len();
                if self.charge(bytes) {
                    self.targets[index].label = Some(label.into());
                    return;
                }
            }
            self.omitted_results = true;
        }
    }

    fn local(&mut self, index: usize, path: &Path) {
        let label = project_label(self.root.as_deref(), path);
        if let Some(label) = label
            .as_ref()
            .filter(|label| !self.revision || !Path::new(label).is_absolute())
        {
            self.project_count += 1;
            self.project_path = (self.project_count == 1).then(|| label.clone());
        }
        self.label(
            index,
            label
                .as_deref()
                .filter(|label| !self.revision || !Path::new(label).is_absolute()),
        );
    }

    fn missing(&mut self, index: usize, error: bool) {
        self.incomplete = true;
        if let Some(target) = self.targets.get_mut(index) {
            target.gap = true;
            target.error |= error;
        }
    }

    fn start_file(&mut self, index: usize, label: Option<String>, status: &'static str) {
        let mut bytes = 0;
        let label_available = label.is_some();
        let label = label.filter(|label| {
            if index >= self.targets.len() || label.len() > self.remaining {
                return false;
            }
            bytes = json_bytes(&json!({"path":label,"status":"partial","symbols":[]})) + 1;
            bytes <= self.remaining
        });
        let omitted = label_available && label.is_none();
        self.draft = Some(Draft {
            index,
            label,
            status,
            bytes,
            symbols: Vec::new(),
            more_members: 0,
            omitted,
        });
    }

    fn symbol(&mut self, entry: &OutlineEntry, output: &str, start: usize) {
        let Some(file) = &mut self.draft else { return };
        let is_summary = entry.kind == "test_summary";
        self.symbol_count += usize::from(!is_summary);
        if file.omitted || file.label.is_none() {
            return;
        }
        let row = output[start..].trim_end_matches('\n');
        let label = if is_summary {
            row
        } else {
            row.rsplit_once(' ').map_or(row, |(label, _)| label)
        };
        if entry
            .name
            .len()
            .saturating_add(entry.kind.len())
            .saturating_add(label.len())
            > self.remaining.saturating_sub(file.bytes)
        {
            file.omitted = true;
            return;
        }
        let value = if is_summary {
            json!({"kind":entry.kind,"label":label})
        } else {
            json!({"kind":entry.kind,"name":entry.name,"label":label,"line":entry.range.start_line + 1,
                "startLine":entry.range.start_line + 1, "endLine":entry.range.end_line + 1})
        };
        let bytes = json_bytes(&value) + 1;
        if file.bytes + bytes > self.remaining {
            file.omitted = true;
        } else {
            file.bytes += bytes;
            file.symbols.push((output.len(), value));
        }
    }

    fn accept_file(&mut self, shown: bool) {
        let Some(file) = self.draft.take() else {
            return;
        };
        let index = file.index;
        self.file_count += usize::from(shown);
        let kept = file.label.is_some() && self.charge(file.bytes);
        let detail_index = if let Some(target) = self.targets.get_mut(index) {
            target.shown += usize::from(shown);
            if kept {
                let i = target.files.len();
                let mut row = json!({"path":file.label,"status":file.status,
                    "symbols":file.symbols.into_iter().map(|(_, symbol)| symbol).collect::<Vec<_>>()});
                if file.more_members != 0 {
                    row["moreMembers"] = json!(file.more_members);
                }
                target.files.push(row);
                Some(i)
            } else {
                None
            }
        } else {
            None
        };
        let gap = file.status != "shown";
        if self.in_batch && shown {
            self.accepted.push(Accepted {
                index,
                detail_index,
                gap,
                omitted: file.omitted,
            });
        } else {
            self.omitted_results |= file.omitted;
            if gap {
                self.missing(index, file.status == "error");
            }
        }
    }

    fn walk(&mut self, index: usize, discovery: &OutlineFileDiscovery) {
        if discovery.walk_truncated || discovery.collection_truncated {
            self.cuts.store = true;
        }
        if discovery.walk_truncated
            || discovery.collection_truncated
            || discovery.skipped_foreign_mounts > 0
        {
            self.missing(index, false);
        }
    }

    fn finish(mut self, response: &Response) -> OutlineFacts {
        let complete = !self.incomplete
            && response.data["complete"] != false
            && !self
                .targets
                .iter()
                .any(|target| target.shown < target.expected)
            && !self.cuts.rows
            && !self.cuts.bytes
            && !self.cuts.store
            && !self.cuts.time;
        let cut_reasons = [
            (self.cuts.rows, "rows"),
            (self.cuts.bytes, "bytes"),
            (self.cuts.store, "store_cap"),
            (self.cuts.time, "time_limit"),
        ]
        .into_iter()
        .filter_map(|(cut, code)| cut.then_some(code))
        .collect();
        let detail = response.success.then(|| {
            let omitted = self.count.saturating_sub(self.targets.len());
            let targets = self.targets.drain(..).map(|target| {
                let status = target.status();
                let mut row = json!({"status":status,"requested":target.requested,"files":target.files});
                if let Some(label) = target.label { row["target"] = json!(label); }
                row
            }).collect::<Vec<_>>();
            let mut detail = json!({"targets":targets});
            if self.more_files != 0 {
                detail["moreFiles"] = json!(self.more_files);
            }
            if omitted != 0 || self.omitted_results {
                detail["truncated"] = json!(true);
                if omitted != 0 && !self.omitted_results { detail["omittedItems"] = json!(omitted); }
            }
            let bytes = json_bytes(&detail);
            if bytes <= self.limit {
                if self.plain_single_file && !self.revision && complete && self.project_path.is_some()
                    && omitted == 0 && !self.omitted_results && !crate::capture::has_read_disclosures(response)
                {
                    crate::capture::fit_whole_output(detail.as_object_mut().unwrap(), bytes, self.limit);
                }
                return Some(detail);
            }
            if detail.get("omittedItems").is_some() {
                detail.as_object_mut().unwrap().remove("omittedItems");
            }
            (json_bytes(&detail) <= self.limit).then_some(detail)
        }).flatten();
        OutlineFacts {
            project_path: if self.cuts.rows {
                None
            } else {
                self.project_path
            },
            target_count: self.count,
            symbol_count: self.symbol_count,
            file_count: self.file_count,
            folder: self.single_dir,
            complete,
            cut_reasons,
            detail,
        }
    }
}

pub(super) fn single(reference: Option<&str>) {
    active(|page| {
        page.targets(1, "structure", false, reference);
        if let Some(target) = page.targets.first_mut() {
            target.expected = 1;
        }
    });
}

pub(super) fn folder(req: &RawRequest) {
    active(|page| {
        page.single_dir = true;
        page.targets(1, "structure", include_tests_param(req), None);
    });
}

pub(super) fn array(req: &RawRequest, files: &[Value], capped: bool) {
    active(|page| {
        page.targets(files.len(), "structure", include_tests_param(req), None);
        page.array_indices = Some(
            files
                .iter()
                .zip(&mut page.targets)
                .enumerate()
                .filter_map(|(index, (file, target))| {
                    target.expected = 1;
                    if file.is_string() {
                        Some(index)
                    } else {
                        page.incomplete = true;
                        None
                    }
                })
                .collect(),
        );
        page.cuts.rows = capped;
    });
}

pub(super) fn resolved(file: &str, path: &Path) {
    active(|page| {
        if is_http_url(file) {
            page.label(page.index, Some(file));
        } else {
            page.local(page.index, path);
        }
    });
}

pub(super) fn github(file: &str, run: impl FnOnce() -> Response) -> Response {
    let response = run();
    if response.success {
        active(|page| page.label(page.index, Some(file)));
        single_file();
        single_done(response.data["complete"] != false);
    }
    response
}

pub(super) fn single_file() {
    active(|page| {
        page.url_rendered_bytes = 0;
        let label = page
            .targets
            .get(page.index)
            .and_then(|target| target.label.clone());
        page.start_file(page.index, label, "shown");
    });
}

pub(super) fn symbol(entry: &OutlineEntry, output: &str, start: usize) {
    active(|page| page.symbol(entry, output, start));
}

pub(super) fn more_members(additional: usize) {
    active(|page| {
        let Some(file) = &mut page.draft else { return };
        // Charge the optional counter once, reserving room for any integer value.
        let bytes = b",\"moreMembers\":18446744073709551615".len();
        if file.more_members == 0 {
            if file.bytes + bytes > page.remaining {
                file.omitted = true;
                return;
            }
            file.bytes += bytes;
        }
        file.more_members += additional;
    });
}

pub(super) fn url_rendered(text: &str) {
    active(|page| page.url_rendered_bytes = text.len());
}

pub(super) fn url_cap(text: &str, ceiling: usize, narrow: &str, download_limited: bool) {
    active(|page| {
        page.cuts.store |= download_limited;
        let total = text.len();
        if total <= ceiling {
            return;
        }
        page.cuts.bytes = true;
        // The wrapper adds a header to the outline. Keep only complete symbol
        // rows in the source prefix that cap_text leaves before its footer.
        let footer = format!("\ntruncated at {ceiling} of {total} bytes; narrow with {narrow}");
        let limit = ceiling.saturating_sub(footer.len());
        let added = total.saturating_sub(page.url_rendered_bytes);
        if let Some(draft) = &mut page.draft {
            draft
                .symbols
                .retain(|(end, _)| end.saturating_add(added) <= limit);
        }
    });
}

pub(super) fn single_done(complete: bool) {
    active(|page| {
        if let Some(file) = &mut page.draft {
            if !complete {
                file.status = "partial";
            }
        }
        if !page.in_batch {
            page.accept_file(true);
        }
    });
}

pub(super) fn plain_single_file() {
    // The local single-file tree prints only the file heading and the symbol
    // rows captured as labels. Other modes can add headings or diagnostics.
    active(|page| page.plain_single_file = !page.in_batch);
}

pub(super) fn batch_start(count: usize) {
    active(|page| {
        page.in_batch = true;
        if page.single_dir {
            if let Some(target) = page.targets.first_mut() {
                target.expected = count;
            }
        }
    });
}

pub(super) fn batch_local(index: usize, path: &Path) {
    active(|page| {
        if !page.single_dir {
            page.local(page.batch_index(index), path);
        }
    });
}

pub(super) fn batch_remote(index: usize, url: &str) {
    active(|page| page.label(page.batch_index(index), Some(url)));
}

pub(super) fn batch_directory(index: usize, count: usize, discovery: &OutlineFileDiscovery) {
    active(|page| {
        let index = page.batch_index(index);
        if let Some(target) = page.targets.get_mut(index) {
            target.expected = count;
        }
        page.walk(index, discovery);
    });
}

pub(super) fn batch_problem(index: usize, path: Option<&Path>, error: bool) {
    active(|page| {
        let index = page.batch_index(index);
        page.missing(index, error);
        if let Some(label) = path.and_then(|path| project_label(page.root.as_deref(), path)) {
            page.start_file(index, Some(label), if error { "error" } else { "skipped" });
            page.accept_file(false);
        }
    });
}

pub(super) fn batch_file(index: usize, path: &Path, status: &'static str) {
    active(|page| {
        let label = project_label(page.root.as_deref(), path);
        page.start_file(page.batch_index(index), label, status);
    });
}

pub(super) fn batch_structure(index: usize, outline: &super::FileOutline) {
    batch_file(
        index,
        &outline.absolute_path,
        if outline.structure.recovery.is_some() {
            "partial"
        } else {
            "shown"
        },
    );
}

pub(super) fn batch_url(index: usize, run: impl FnOnce() -> Response) -> Response {
    active(|page| {
        page.index = page.batch_index(index);
        page.draft = None;
    });
    let response = run();
    if !response.success {
        active(|page| page.draft = None);
        batch_problem(index, None, true);
    }
    response
}

pub(super) fn hold_file() {
    active(|page| page.pending = page.draft.take());
}

pub(super) fn resume_file() {
    active(|page| page.draft = page.pending.take());
}

pub(super) fn accept_file() {
    active(|page| page.accept_file(true));
}

pub(super) fn revoke_file() {
    active(|page| {
        if let Some(file) = page.accepted.pop() {
            if let Some(target) = page.targets.get_mut(file.index) {
                target.shown -= 1;
                if let Some(detail_index) = file.detail_index {
                    target.files.remove(detail_index);
                }
            }
        }
    });
}

pub(super) fn batch_done(rendered: &RenderedOutline) {
    active(|page| {
        page.more_files = rendered.more_files;
        page.cuts.bytes |= rendered.truncated;
        page.cuts.time |= rendered.deadline_reached;
        for file in std::mem::take(&mut page.accepted) {
            page.omitted_results |= file.omitted;
            if file.gap {
                page.missing(file.index, true);
            }
        }
    });
}

pub(super) fn files_mode(req: &RawRequest, count: usize) {
    active(|page| {
        page.targets(count, "files", include_tests_param(req), None);
        page.index = usize::MAX;
    });
}

pub(super) fn next_files_target() {
    active(|page| page.index = page.index.wrapping_add(1));
}

pub(super) fn files_problem(error: bool) {
    active(|page| page.missing(page.index, error));
}

pub(super) fn files_analysis_skip(reason: &str) {
    active(|page| page.cuts.time |= reason == super::ANALYSIS_INCOMPLETE);
}

pub(super) fn files_group(path: &Path, discovery: &OutlineFileDiscovery) {
    active(|page| {
        page.single_dir = page.count == 1;
        page.local(page.index, path);
        page.walk(page.index, discovery);
    });
}

pub(super) fn files_group_range(root: usize, nodes: usize, files: Range<usize>) {
    active(|page| {
        if page.index < page.targets.len() {
            page.groups.push((page.index, files, root..nodes));
        }
    });
}

pub(super) fn files_rows(
    rows: &[OutlineTableRow],
    entries: &[OutlineFileEntry],
    nodes: &[OutlineDirectoryNode],
) {
    active(|page| {
        for row in rows {
            match *row {
                OutlineTableRow::File(id) => {
                    let entry = &entries[id];
                    let status = if entry.parse_failed {
                        "error"
                    } else if entry.recovery.is_some()
                        || (entry.symbols.is_none()
                            && crate::data_layer::grammar::downloaded_language(
                                &entry.absolute_path,
                            )
                            .is_some())
                        || (entry.lines.is_none() && entry.language != "binary")
                    {
                        "partial"
                    } else {
                        "shown"
                    };
                    let group = page.groups.partition_point(|(_, files, _)| files.end <= id);
                    let index = page
                        .groups
                        .get(group)
                        .filter(|(_, files, _)| files.contains(&id))
                        .map(|(index, _, _)| *index);
                    let Some(index) = index else {
                        // The detail budget had no room for this file's target,
                        // so the detail leaves the file out. The row still
                        // counts it, and a file with a gap still makes the
                        // outline incomplete, so the row reads the same at
                        // every detail budget.
                        page.file_count += 1;
                        if status != "shown" {
                            page.incomplete = true;
                        }
                        continue;
                    };
                    let label = project_label(page.root.as_deref(), &entry.absolute_path);
                    page.start_file(index, label, status);
                    page.accept_file(true);
                }
                OutlineTableRow::Rollup(id) => {
                    let budget_cut = !super::directory_is_data_heavy(&nodes[id]);
                    page.cuts.bytes |= budget_cut;
                    let group = page.groups.partition_point(|(_, _, dirs)| dirs.end <= id);
                    if let Some((index, _, dirs)) = page.groups.get(group) {
                        if dirs.contains(&id) {
                            if budget_cut {
                                page.missing(*index, false);
                            } else {
                                page.targets[*index].shown += 1;
                            }
                        }
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_capture_keeps_request_order_at_the_batch_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("alpha.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(root.join("beta.rs"), "fn beta() {}\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                ..Default::default()
            },
        );
        let request = serde_json::from_value(json!({
            "id":"outline-capture-deadline", "command":"outline", "files":["beta.rs","alpha.rs"],
        }))
        .unwrap();
        let slot = crate::capture::Slot::new(2048);
        let _active = crate::capture::enter(Some(slot.clone()));
        super::super::OUTLINE_BATCH_DEADLINE_AFTER_FILES.set(Some(1));
        let response = super::super::handle_outline(&request, &ctx);
        super::super::OUTLINE_BATCH_DEADLINE_AFTER_FILES.set(None);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["files_shown"], 1);
        let Some(Facts::Outline(facts)) = slot.take() else {
            panic!("missing outline facts")
        };
        assert_eq!(facts.target_count, 2);
        assert!(facts.project_path.is_none());
        assert!(!facts.complete);
        assert_eq!(facts.cut_reasons, ["time_limit"]);
        assert_eq!(
            facts.detail.unwrap(),
            json!({"moreFiles":1,"targets":[
                {"target":"beta.rs","status":"skipped","requested":{"mode":"structure"},"files":[]},
                {"target":"alpha.rs","status":"shown","requested":{"mode":"structure"},"files":[
                    {"path":"alpha.rs","status":"shown","symbols":[{"kind":"function","name":"alpha","label":"  - fn   alpha","line":1,"startLine":1,"endLine":1}]}
                ]}
            ]})
        );
    }

    #[test]
    fn outline_files_mode_counts_listed_files_without_detail_room() {
        // The row's file count must describe the reply even when the detail
        // has no room for any files.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/alpha.rs"), "fn alpha() {}\n").unwrap();
        std::fs::write(root.join("src/beta.rs"), "fn beta() {}\n").unwrap();
        std::fs::write(root.join("src/notes.txt"), "notes\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let request = serde_json::from_value(json!({
            "id":"outline-files-no-detail", "command":"outline",
            "directory":root.join("src"), "files":true,
        }))
        .unwrap();
        let mut counts = Vec::new();
        for limit in [0, 4096] {
            let slot = crate::capture::Slot::new(limit);
            let _active = crate::capture::enter(Some(slot.clone()));
            let response = super::super::handle_outline(&request, &ctx);
            assert!(response.success, "{response:?}");
            let Some(Facts::Outline(facts)) = slot.take() else {
                panic!("missing outline facts")
            };
            assert!(facts.folder, "files mode listed a known directory");
            counts.push((facts.file_count, facts.complete));
        }
        assert_eq!(counts[0].0, 3, "{counts:?}");
        assert_eq!(counts[0], counts[1], "{counts:?}");
    }
}
