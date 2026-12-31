//! Display-only facts from the admitted target and the page that survived rendering.

use super::{
    has_requested_range, read_window, AppContext, GithubReadCompletion, RawRequest, Response,
};
use crate::capture::{self, Facts};
use crate::hashline::snapshot::{LineRange, TaggedRendering, TaglessRendering};
use serde_json::{json, Map, Value};
use std::{
    cell::RefCell,
    io,
    path::{Path, PathBuf},
};

pub struct ReadFacts {
    pub path: Option<PathBuf>,
    pub fields: Map<String, Value>,
    pub detail: Option<Value>,
}

struct Draft {
    path: Option<PathBuf>,
    page: Page,
    limit: usize,
}

#[derive(Default)]
enum Page {
    #[default]
    Other,
    Text {
        clipped: Vec<usize>,
        elided: Option<LineRange>,
        bytes: bool,
        rows: bool,
    },
    Directory {
        start: u64,
        row_cap: bool,
        scan_cap: bool,
    },
    Picture {
        format: &'static str,
        bytes: bool,
    },
    Github {
        discussion: Option<Value>,
        // The row names the discussion and its repository and counts its
        // comments, so these stay in the record even when the detail is cut.
        facts: Map<String, Value>,
        omitted: bool,
        bytes: bool,
        incomplete: bool,
    },
}

thread_local! {
    static DRAFT: RefCell<Option<Draft>> = const { RefCell::new(None) };
}

fn scoped<T>(limit: usize, work: impl FnOnce() -> T) -> (T, Draft) {
    struct Restore(Option<Draft>);
    impl Drop for Restore {
        fn drop(&mut self) {
            DRAFT.replace(self.0.take());
        }
    }
    let _restore = Restore(DRAFT.replace(Some(Draft {
        path: None,
        page: Page::Other,
        limit,
    })));
    let result = work();
    (result, DRAFT.take().expect("active read capture"))
}

pub(super) fn read(
    req: &RawRequest,
    ctx: &AppContext,
    handler: impl FnOnce(&RawRequest, &AppContext) -> Response,
) -> Response {
    let Some(slot) = capture::current() else {
        return crate::bounded_io_command::command(req, ctx, handler);
    };
    let (response, draft) = scoped(slot.detail_limit(), || {
        crate::bounded_io_command::command(req, ctx, handler)
    });
    slot.store_with("read", || Some(Facts::Read(draft.finish(req, &response))));
    response
}

pub(super) fn io<T: Send + 'static>(
    path: &Path,
    work: impl FnOnce(PathBuf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let limit = DRAFT.with(|state| state.borrow().as_ref().map(|state| state.limit));
    let Some(limit) = limit else {
        return crate::bounded_io::run(path, None, work);
    };
    // The I/O helper may outlive a timed-out reply. Only accept its facts if
    // it returned in time, rather than letting it write into the caller's slot.
    let (result, draft) = crate::bounded_io::run(path, None, move |path| {
        let (result, draft) = scoped(limit, || work(path));
        result.map(|result| (result, draft))
    })?;
    update(|state| state.page = draft.page);
    Ok(result)
}

fn update(f: impl FnOnce(&mut Draft)) {
    DRAFT.with_borrow_mut(|state| {
        if let Some(state) = state {
            f(state);
        }
    });
}

pub(super) fn admit_path(path: &Path) {
    update(|state| state.path = Some(path.to_owned()));
}

pub(super) fn text(clipped: &[usize], bytes: bool) {
    streamed_text(clipped, bytes, false);
}

pub(super) fn streamed_text(clipped: &[usize], bytes: bool, rows: bool) {
    update(|state| {
        state.page = Page::Text {
            clipped: clipped.to_vec(),
            elided: None,
            bytes,
            rows,
        }
    });
}

pub(super) fn tagged(rendering: &TaggedRendering) {
    update(|state| {
        state.page = Page::Text {
            clipped: rendering.display_truncated_lines.iter().copied().collect(),
            elided: rendering.elided_range,
            bytes: rendering.elided_range.is_some(),
            rows: false,
        }
    });
}

pub(super) fn tagless(rendering: &TaglessRendering) {
    update(|state| {
        state.page = Page::Text {
            clipped: Vec::new(),
            elided: rendering.elided_range,
            bytes: rendering.elided_range.is_some(),
            rows: false,
        }
    });
}

pub(super) fn directory(
    req: &RawRequest,
    start: u64,
    end: Option<u64>,
    count: usize,
    available: usize,
    scan_cap: bool,
) {
    update(|state| {
        let requested = end
            .map(|end| end.saturating_sub(start.saturating_sub(1)))
            .or_else(|| {
                req.params["limit"]
                    .as_u64()
                    .or_else(|| req.params["limit"].as_str()?.parse().ok())
            })
            .filter(|&n| n > 0);
        let row_cap = count < available && requested.is_none_or(|n| n > count as u64);
        state.page = Page::Directory {
            start,
            row_cap,
            scan_cap,
        };
    });
}

pub(super) fn github(completion: &GithubReadCompletion) {
    update(|state| {
        let discussion = completion.document.as_ref().and_then(|doc| {
            // Avoid cloning a value that cannot fit even without JSON framing.
            (doc.title.len() <= state.limit)
                .then(|| json!({"number":doc.number, "title":doc.title}))
        });
        let mut facts = Map::new();
        if let Some(doc) = completion.document.as_ref() {
            copy_number(&mut facts, "number", &json!(doc.number));
            let comments = doc.comments_total_count.unwrap_or(doc.comments.len());
            copy_number(&mut facts, "commentCount", &json!(comments));
            let repository = doc.repository.trim();
            // Record labels are plain text of at most 200 bytes.
            if !repository.is_empty()
                && repository.len() <= 200
                && !repository.contains(char::is_control)
            {
                facts.insert("repository".into(), json!(repository));
            }
        }
        state.page = Page::Github {
            omitted: discussion.is_none() && completion.document.is_some(),
            facts,
            discussion,
            bytes: completion.page_cut_by_size,
            incomplete: completion.document_gap,
        };
    });
}

pub(super) fn media(media: super::SniffedMedia, size: u64) {
    update(|state| {
        if let super::SniffedMedia::Image(kind) = media {
            state.page = Page::Picture {
                format: kind.mime().trim_start_matches("image/"),
                bytes: size > super::MAX_FILE_READ_BYTES,
            };
        }
    });
}

impl Draft {
    fn finish(self, req: &RawRequest, response: &Response) -> ReadFacts {
        let Self { path, page, limit } = self;
        let mut facts = ReadFacts {
            path,
            fields: Map::new(),
            detail: None,
        };
        if !response.success {
            return facts;
        }
        let data = &response.data;
        let file = req.params["file"].as_str().unwrap_or_default();
        let mut cuts = Cuts::default();
        let (kind, detail) = if super::is_github_read_target(file) {
            let kind = if file.starts_with("issue://") {
                "github_issue"
            } else {
                "github_pull_request"
            };
            let mut detail = json!({"entries": []});
            facts.path = None;
            if let Page::Github {
                discussion,
                facts: discussion_facts,
                omitted,
                bytes,
                incomplete,
            } = page
            {
                facts.fields.extend(discussion_facts);
                cuts.bytes = bytes;
                cuts.store = incomplete;
                if omitted {
                    mark_cut(&mut detail, 1);
                } else if let Some(entry) = discussion {
                    detail = page_detail(detail, "entries", 1, [entry], limit);
                }
            }
            (kind, detail)
        } else if let Some(entries) = data["entries"].as_array() {
            let shown = data["entries_shown"].as_u64().unwrap_or(0);
            facts.fields.insert("shownEntries".into(), json!(shown));
            let total_key = if data["total_entries_exact"] == true {
                "totalEntries"
            } else {
                "totalEntriesLowerBound"
            };
            copy_number(&mut facts.fields, total_key, &data["total_entries"]);
            if let Page::Directory {
                start,
                row_cap,
                scan_cap,
            } = page
            {
                if start > 1 {
                    copy_number(&mut facts.fields, "offset", &json!(start - 1));
                }
                cuts.rows = row_cap;
                cuts.store = scan_cap;
            }
            // The handler appends its paging trailer after computing entries_shown.
            let shown = shown as usize;
            let names = (0..shown).zip(entries).map(|(_, entry)| entry.clone());
            (
                "folder",
                page_detail(json!({"entries": []}), "entries", shown, names, limit),
            )
        } else if let Some(picture) = data["attachments"]
            .get(0)
            .filter(|part| part["kind"] == "image")
        {
            let mut sizes = Map::new();
            for (field, source, shown) in [
                ("widthPx", "source_width", "width"),
                ("heightPx", "source_height", "height"),
            ] {
                copy_number(
                    &mut sizes,
                    field,
                    picture.get(source).unwrap_or(&picture[shown]),
                );
            }
            copy_number(&mut sizes, "shownWidthPx", &picture["width"]);
            copy_number(&mut sizes, "shownHeightPx", &picture["height"]);
            if let Some(format) = picture["mime"]
                .as_str()
                .and_then(|mime| mime.strip_prefix("image/"))
            {
                sizes.insert("imageFormat".into(), json!(format));
            }
            facts.fields.extend(sizes.clone());
            ("picture", Value::Object(sizes))
        } else if let Page::Picture { format, bytes } = page {
            cuts.bytes = bytes;
            facts.fields.insert("imageFormat".into(), json!(format));
            ("picture", json!({"imageFormat":format}))
        } else if data["binary"] == true || data.get("attachments").is_some() {
            (
                "binary",
                json!({"readKind":"binary", "byteSize":data["byte_size"]}),
            )
        } else {
            let (clipped, elided, bytes, rows) = match page {
                Page::Text {
                    clipped,
                    elided,
                    bytes,
                    rows,
                } => (clipped, elided, bytes, rows),
                _ => (Vec::new(), None, false, false),
            };
            cuts.bytes = bytes;
            cuts.clipped = !clipped.is_empty();
            cuts.elided = elided.is_some();
            cuts.rows = rows;
            let total = data["total_lines"].as_u64();
            if let Ok(window) = read_window(req) {
                let end = window.end.unwrap_or_else(|| {
                    u64::from(window.start.saturating_add(window.limit).saturating_sub(1))
                });
                if has_requested_range(req) {
                    facts
                        .fields
                        .insert("askedStart".into(), json!(window.start));
                    facts.fields.insert("askedEnd".into(), json!(end));
                } else {
                    cuts.rows |= total.is_some_and(|total| total > end);
                }
            }
            copy_number(&mut facts.fields, "totalLines", &data["total_lines"]);
            let shown = data["lines_read"].as_u64().unwrap_or(0) as usize;
            if shown > 0 {
                copy_number(&mut facts.fields, "shownStart", &data["start_line"]);
                copy_number(&mut facts.fields, "shownEnd", &data["end_line"]);
            }
            let rows = text_rows(data, shown, &clipped)
                .chain(elided.map(|range| json!({"elidedFrom":range.start, "elidedTo":range.end})));
            let document = data["kind"] == "document";
            if document {
                facts
                    .fields
                    .insert("documentFormat".into(), data["format"].clone());
            }
            (
                if document { "document" } else { "text" },
                page_detail(
                    json!({"lines": []}),
                    "lines",
                    shown + usize::from(elided.is_some()),
                    rows,
                    limit,
                ),
            )
        };
        facts.fields.insert("readKind".into(), json!(kind));
        cuts.write(&mut facts.fields);
        facts.detail = (bytes(&detail) <= limit).then_some(detail);
        facts
    }
}

fn copy_number(fields: &mut Map<String, Value>, key: &str, value: &Value) {
    if let Some(value) = value.as_u64().filter(|n| i64::try_from(*n).is_ok()) {
        fields.insert(key.into(), json!(value));
    }
}

#[derive(Default)]
struct Cuts {
    rows: bool,
    bytes: bool,
    store: bool,
    clipped: bool,
    elided: bool,
}

impl Cuts {
    fn write(self, fields: &mut Map<String, Value>) {
        let cuts: Vec<_> = [
            (self.rows, "rows"),
            (self.bytes, "bytes"),
            (self.store, "store_cap"),
            (self.clipped, "line_clipped"),
            (self.elided, "elided"),
        ]
        .into_iter()
        .filter_map(|(cut, code)| cut.then_some(code))
        .collect();
        if !cuts.is_empty() {
            fields.insert("cutReasons".into(), json!(cuts));
        }
    }
}

fn text_rows<'a>(
    data: &'a Value,
    shown: usize,
    clipped: &'a [usize],
) -> impl Iterator<Item = Value> + 'a {
    let text = data["content"].as_str().unwrap_or_default();
    let tag = data["hashline_tag"].as_str();
    let text = if let Some(tag) = tag {
        // The header can contain a newline in the requested path. Its byte
        // length is known without scanning any of the name or display text.
        let header_bytes = data["requested_path"].as_str().map_or(0, str::len) + tag.len() + 4;
        text.get(header_bytes..).unwrap_or_default()
    } else {
        text
    };
    (0..shown).zip(text.split_terminator('\n')).map(move |(_, row)| {
        let (line, text) = row.split_once(':').expect("renderer numbered the visible line");
        let line: usize = line.trim_start().parse().expect("renderer used a line number");
        let text = if tag.is_some() { text } else { text.strip_prefix(' ').unwrap_or(text) };
        if clipped.binary_search(&line).is_ok() {
            json!({"line":line, "text":text.strip_suffix("... (truncated)").unwrap_or(text), "clipped":true})
        } else {
            json!({"line":line, "text":text})
        }
    })
}

// These bodies contain only strings, integers, booleans, arrays and objects.
// Compact JSON escaping gives their canonical byte length regardless of key order.
fn bytes(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |v| v.len())
}

fn mark_cut(body: &mut Value, omitted: usize) {
    body["truncated"] = json!(true);
    body["omittedItems"] = json!(omitted);
}

fn page_detail(
    mut body: Value,
    key: &str,
    total: usize,
    rows: impl IntoIterator<Item = Value>,
    limit: usize,
) -> Value {
    let mut size = bytes(&body);
    let mut kept = 0;
    for (index, row) in rows.into_iter().enumerate() {
        let remaining = total.saturating_sub(index + 1);
        let reserve = if remaining == 0 {
            0
        } else {
            r#","truncated":true,"omittedItems":"#.len() + remaining.to_string().len()
        };
        let row_bytes = bytes(&row) + usize::from(index > 0);
        if size.saturating_add(row_bytes).saturating_add(reserve) > limit {
            break;
        }
        body[key]
            .as_array_mut()
            .expect("read detail rows")
            .push(row);
        size += row_bytes;
        kept += 1;
    }
    if kept < total {
        mark_cut(&mut body, total - kept);
    }
    body
}

impl ReadFacts {
    /// Keep a revision too long or otherwise invalid for a record label ahead of result rows.
    /// Repack only the bounded prefix already collected by the handler.
    pub fn detail_with_revision(detail: Value, revision: &str, limit: usize) -> Option<Value> {
        let mut detail = detail;
        let list = ["lines", "entries"]
            .into_iter()
            .find(|key| detail[*key].is_array());
        let old_omitted = detail["omittedItems"].as_u64().unwrap_or(0) as usize;
        let rows = list.map(|key| std::mem::take(detail[key].as_array_mut().unwrap()));
        if revision.len() <= limit {
            detail["revision"] = json!(revision);
            detail["recordMoved"] = json!(["revision"]);
        }
        let total = old_omitted + rows.as_ref().map_or(0, Vec::len);
        if total > 0 {
            mark_cut(&mut detail, total);
        }
        if detail.get("revision").is_none() || bytes(&detail) > limit {
            let body = detail.as_object_mut().unwrap();
            body.remove("revision");
            body.remove("recordMoved");
            detail["recordOmitted"] = json!(["revision"]);
        }
        if list.is_some() {
            let body = detail.as_object_mut().unwrap();
            body.remove("truncated");
            body.remove("omittedItems");
        }
        if let Some((key, rows)) = list.zip(rows) {
            detail = page_detail(detail, key, total, rows, limit);
        }
        (bytes(&detail) <= limit).then_some(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github_read::{GithubDocument, GithubFetchRequest, GithubFetcher, GithubReadError};
    use std::sync::Arc;

    struct IssueFixture;

    impl GithubFetcher for IssueFixture {
        fn fetch(&self, _: &GithubFetchRequest) -> Result<GithubDocument, GithubReadError> {
            Ok(GithubDocument {
                repository: "fixture/project".into(),
                number: 42,
                title: "A structured discussion".into(),
                body: "Discussion body must not enter the display detail".into(),
                ..Default::default()
            })
        }
    }

    #[test]
    fn issue_read_captures_discussion_metadata_but_no_path_or_body() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            crate::context::default_language_provider_factory(),
            crate::config::Config {
                project_root: Some(dir.path().into()),
                storage_dir: Some(dir.path().join("store")),
                github: crate::config::GithubConfig {
                    read: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let db = ctx.storage_dir().join("aft.db");
        let engine = super::super::GithubReadEngine::new(
            super::super::sqlite_cache_store(db.clone()),
            Arc::new(IssueFixture),
            Arc::new(super::super::ReqwestGithubImageDownloader),
            Arc::new(super::super::SystemGithubReadClock),
        );
        super::super::GITHUB_READ_ENGINES
            .lock()
            .unwrap()
            .insert(db.clone(), Arc::new(engine));
        let req = RawRequest {
            id: "issue-record".into(),
            command: "read".into(),
            params: json!({"file":"issue://fixture/project/42"}),
            lsp_hints: None,
            session_id: None,
        };
        let slot = capture::Slot::new(1024);
        let _guard = capture::enter(Some(slot.clone()));
        // Without a call budget the read takes the default 5 s I/O budget and
        // waits for GitHub only until 1 s before it ends. A slow hosted runner
        // can spend most of that on setup before the in-process fixture
        // answers, and the read then replies `github_read_pending`. This test
        // checks what the capture keeps, not the wait, so give the call a
        // budget long enough that the read waits for the fixture's answer.
        let _budget = crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(
            std::time::Duration::from_secs(60),
        )));
        let response = super::super::handle_read(&req, &ctx);
        super::super::GITHUB_READ_ENGINES
            .lock()
            .unwrap()
            .remove(&db);
        assert!(response.success, "{}", response.data);
        assert!(response.data["content"]
            .as_str()
            .unwrap()
            .contains("Discussion body"));
        let Some(Facts::Read(facts)) = slot.take() else {
            panic!("expected a read capture");
        };
        assert_eq!(facts.fields["readKind"], "github_issue");
        assert_eq!(facts.fields["number"], 42);
        assert_eq!(facts.fields["repository"], "fixture/project");
        assert_eq!(facts.fields["commentCount"], 0);
        assert_eq!(facts.path, None);
        assert_eq!(
            facts.detail,
            Some(json!({"entries":[{"number":42,"title":"A structured discussion"}]}))
        );
    }

    #[test]
    fn kind_invalid_revision_has_priority_over_the_already_bounded_result_rows() {
        let revision = "x".repeat(201);
        let lines = (1..=4)
            .map(|line| json!({"line":line,"text":"é\"".repeat(10)}))
            .collect::<Vec<_>>();
        let detail =
            ReadFacts::detail_with_revision(json!({"lines":lines}), &revision, 360).unwrap();
        assert_eq!(detail["recordMoved"], json!(["revision"]));
        assert_eq!(detail["revision"], revision);
        assert!(bytes(&detail) <= 360);
        assert_eq!(
            detail["lines"].as_array().unwrap().len()
                + detail["omittedItems"].as_u64().unwrap() as usize,
            4
        );
        assert_eq!(detail["lines"][0], lines[0]);

        let detail =
            ReadFacts::detail_with_revision(json!({"lines":lines}), &revision, 180).unwrap();
        assert_eq!(detail["recordOmitted"], json!(["revision"]));
        assert_eq!(detail["lines"][0], lines[0]);
        assert!(detail.get("revision").is_none());
        assert!(bytes(&detail) <= 180);
    }
}
