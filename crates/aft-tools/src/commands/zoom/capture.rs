//! Collect display facts without adding them to the agent's response.

use super::{
    is_github_read_target, is_http_url, AppContext, RawRequest, Response, RevisionSession,
};
use crate::capture::{self, Facts};
use crate::commands::read_manifest::ReadManifestPaths;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

const RECORD_BYTES: usize = 16 * 1024;
const RECORD_SYMBOLS: usize = 64;

#[derive(Clone, Default)]
pub struct ZoomFacts {
    pub target_count: usize,
    pub project_path: Option<String>,
    pub symbols: Vec<String>,
    pub symbols_lost: bool,
    /// Every symbol name the call asked for, counted even when `symbols`
    /// could not keep the names.
    pub symbol_count: usize,
    pub targets: Vec<Value>,
    pub requests_lost: bool,
    pub omitted_items: usize,
    pub complete: bool,
    pub bytes_cut: bool,
    pub time_cut: bool,
}

struct PendingTarget {
    input: Option<String>,
    remote: bool,
    resolved: Option<PathBuf>,
    requested: Option<Value>,
    leaves: Range<usize>,
}

struct Capture {
    facts: ZoomFacts,
    root: Option<PathBuf>,
    targets: Vec<PendingTarget>,
    target: Option<usize>,
    leaf: usize,
    followed: BTreeMap<usize, PathBuf>,
    first_untracked_follow: Option<usize>,
    target_bytes: usize,
    request_bytes: usize,
    record_bytes: usize,
    result_bytes: usize,
    path_bytes: usize,
}

thread_local! {
    static ACTIVE: RefCell<Option<Capture>> = const { RefCell::new(None) };
}

struct Restore(Option<Capture>);

impl Drop for Restore {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.replace(self.0.take()));
    }
}

pub(super) fn run(
    req: &RawRequest,
    ctx: &AppContext,
    invoke: impl FnOnce() -> Response,
) -> Response {
    let slot = capture::current();
    let state = slot
        .as_ref()
        .map(|slot| Capture::new(req, ctx, slot.detail_limit()));
    let _restore = Restore(ACTIVE.with(|active| active.replace(state)));
    let response = invoke();
    if let Some(slot) = slot {
        if let Some(capture) = ACTIVE.with(|active| active.take()) {
            slot.store_with("zoom", || Some(Facts::Zoom(capture.finish(ctx, &response))));
        }
    }
    response
}

fn with_capture(f: impl FnOnce(&mut Capture)) {
    ACTIVE.with(|active| {
        if let Some(capture) = active.borrow_mut().as_mut() {
            f(capture);
        }
    });
}

pub(super) fn batch_target(index: usize, target: &Value, first_leaf: usize) {
    with_capture(|capture| capture.begin(index, usable(target.get("file")), first_leaf));
}

pub(super) fn single_target(file: &str) {
    with_capture(|capture| capture.begin(0, (!file.trim().is_empty()).then_some(file), 0));
}

pub(super) fn batch_target_end(end: usize) {
    with_capture(|capture| {
        if let Some(target) = capture.current_target() {
            target.leaves.end = end;
        }
    });
}

pub(super) fn leaf(position: usize) {
    with_capture(|capture| capture.leaf = position);
}

pub(super) fn resolved_target(path: &Path) {
    with_capture(|capture| {
        if let Some(target) = capture.current_target().filter(|target| !target.remote) {
            target.resolved = Some(path.to_owned());
        }
    });
}

pub(super) fn followed_path(input: &Path, found: &Path) {
    if found != input {
        with_capture(|capture| {
            if capture
                .current_target()
                .is_some_and(|target| !target.remote)
            {
                if pay(&mut capture.path_bytes, found.as_os_str().len() + 1) {
                    capture.followed.insert(capture.leaf, found.to_owned());
                } else {
                    capture.first_untracked_follow.get_or_insert(capture.leaf);
                }
            }
        });
    }
}

pub(super) fn use_logical_paths(revision: &RevisionSession) {
    with_capture(|capture| {
        for target in &mut capture.targets {
            target.resolved = target
                .resolved
                .take()
                .and_then(|path| revision.logical_path(&path));
        }
        for path in capture.followed.values_mut() {
            // If the revision has no logical path, withhold the temporary file path.
            *path = revision.logical_path(path).unwrap_or_default();
        }
    });
}

pub(super) fn line_range(start: usize, end: usize) {
    with_capture(|capture| {
        if let Some(target) = capture.current_target() {
            target.requested = Some(json!({"startLine":start, "endLine":end}));
        }
    });
}

pub(super) fn selector(selector: &str) {
    with_capture(|capture| capture.set_selector(selector));
}

pub(super) fn parsed(file: &str, names: &[String]) {
    with_capture(|capture| {
        if is_github_read_target(file) {
            if let Some(name) = names.first() {
                capture.set_selector(name);
            }
        } else {
            capture.set_names(names);
        }
    });
}

fn usable(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn pay(remaining: &mut usize, bytes: usize) -> bool {
    if bytes > *remaining {
        return false;
    }
    *remaining -= bytes;
    true
}

fn encoded(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |v| v.len())
}

impl Capture {
    fn new(req: &RawRequest, ctx: &AppContext, limit: usize) -> Self {
        let single = usable(req.params.get("file").or_else(|| req.params.get("url"))).is_some();
        let batch = req.params["targets"].as_array().map_or(0, Vec::len);
        Self {
            facts: ZoomFacts {
                target_count: batch + usize::from(single),
                ..ZoomFacts::default()
            },
            root: ctx
                .config()
                .project_root
                .as_deref()
                .map(crate::path_identity::normalize_path),
            targets: Vec::new(),
            target: None,
            leaf: 0,
            followed: BTreeMap::new(),
            first_untracked_follow: None,
            target_bytes: limit,
            request_bytes: limit,
            record_bytes: RECORD_BYTES,
            result_bytes: limit,
            path_bytes: limit,
        }
    }

    fn begin(&mut self, index: usize, file: Option<&str>, first_leaf: usize) {
        self.target = None;
        self.leaf = first_leaf;
        // The published target needs at least a status and an empty files array.
        // Stop keeping the prefix as soon as its minimum size cannot fit.
        let minimum = b"{\"status\":\"shown\",\"files\":[]}".len();
        if index != self.targets.len() {
            return;
        }
        let remote = file.is_some_and(|file| is_http_url(file) || is_github_read_target(file));
        let input_path = file.and_then(|file| {
            if remote {
                return Some(Path::new(file));
            }
            let path = Path::new(file);
            if path.is_absolute() {
                path.strip_prefix(self.root.as_deref()?).ok()
            } else {
                Some(path)
            }
        });
        let fits = pay(
            &mut self.target_bytes,
            minimum + input_path.map_or(0, |path| path.as_os_str().len()),
        );
        if !fits && self.facts.target_count != 1 {
            return;
        }
        let input = input_path.filter(|_| fits).and_then(|path| {
            if remote {
                file.map(str::to_owned)
            } else {
                relative(path)
            }
        });
        if !fits {
            self.facts.omitted_items += 1;
        }
        self.target = Some(index);
        self.targets.push(PendingTarget {
            input,
            remote,
            resolved: None,
            requested: None,
            leaves: first_leaf..first_leaf,
        });
    }

    fn current_target(&mut self) -> Option<&mut PendingTarget> {
        self.target.and_then(|index| self.targets.get_mut(index))
    }

    fn set_selector(&mut self, selector: &str) {
        if self.target.is_some()
            && selector.len() <= self.request_bytes
            && pay(&mut self.request_bytes, encoded(&selector))
        {
            self.current_target().unwrap().requested = Some(json!(selector));
        } else {
            self.facts.omitted_items += 1;
        }
    }

    fn set_names(&mut self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        self.facts.symbol_count += names.len();
        if !self.facts.symbols_lost {
            self.facts.symbols_lost = names.len() > RECORD_SYMBOLS - self.facts.symbols.len()
                || !pay_strings(&mut self.record_bytes, names);
            if self.facts.symbols_lost {
                self.facts.symbols.clear();
            } else {
                self.facts.symbols.extend_from_slice(names);
            }
        }
        if !self.facts.requests_lost
            && self.target.is_some()
            && pay_strings(&mut self.request_bytes, names)
        {
            self.current_target().unwrap().requested = Some(json!(names));
        } else {
            self.facts.requests_lost = true;
        }
    }
}

fn pay_strings(remaining: &mut usize, strings: &[String]) -> bool {
    strings
        .iter()
        .all(|s| s.len() <= *remaining && pay(remaining, encoded(s).saturating_add(1)))
}

impl Capture {
    fn finish(mut self, ctx: &AppContext, response: &Response) -> ZoomFacts {
        let mapper = ReadManifestPaths::for_context(ctx);
        let project_path = |path: &Path| {
            let mapped = mapper.map(path);
            relative(mapped.strip_prefix(self.root.as_deref()?).ok()?)
        };
        if self.facts.target_count == 1 {
            self.facts.project_path = self
                .targets
                .first()
                .and_then(|target| target.resolved.as_deref().and_then(project_path));
        }
        if !response.success {
            return self.facts;
        }

        let data = &response.data;
        let batch = data["targets"].as_array();
        let same_file = data["symbols"].as_array();
        let leaves = batch.or(same_file);
        self.facts.complete = data["complete"] != false;
        // The URL aggregate cap retains result metadata but replaces the text
        // actually shown. For a leaf, `complete: false` can also mean a download cut.
        self.facts.bytes_cut =
            leaves.is_some() && data["complete"] == false && data["content"].is_string();
        let mut observe = |leaf: &Value| {
            let state = State::leaf(leaf);
            self.facts.complete &= state.status() == "shown";
            self.facts.time_cut |= timed_out(leaf);
            self.facts.bytes_cut |= state.shown && leaf["complete"] == false;
        };
        if let Some(leaves) = leaves {
            for entry in leaves {
                observe(&entry["response"]);
            }
        } else {
            observe(data);
        }

        self.facts.omitted_items += self.facts.target_count.saturating_sub(self.targets.len());
        for target in self.targets {
            let path = if let Some(resolved) = target.resolved {
                project_path(&resolved)
            } else {
                target.input
            };
            let mut result = TargetResult::default();
            let mut add = |position, leaf: &Value| {
                let state = State::leaf(leaf);
                result.state.merge(state);
                if self
                    .first_untracked_follow
                    .is_some_and(|first| position >= first)
                {
                    self.facts.omitted_items += 1;
                    return;
                }
                let followed = state.shown.then(|| self.followed.get(&position)).flatten();
                let projected = followed
                    .filter(|path| !path.as_os_str().is_empty())
                    .and_then(|path| project_path(path));
                let file = if followed.is_some() {
                    projected.as_deref()
                } else {
                    path.as_deref()
                };
                if let Some(file) = file {
                    result.add(
                        file,
                        leaf,
                        state,
                        &mut self.result_bytes,
                        &mut self.facts.omitted_items,
                    );
                }
            };
            if let Some(batch) = batch {
                for position in target.leaves {
                    add(position, &batch[position]["response"]);
                }
            } else if let Some(same_file) = same_file {
                for (position, entry) in same_file.iter().enumerate() {
                    add(position, &entry["response"]);
                }
            } else {
                add(0, data);
            }
            let mut body = json!({"status":result.state.status(), "files":result.files.into_iter().map(FileResult::into_value).collect::<Vec<_>>()});
            if let Some(path) = path {
                body["target"] = json!(path);
            }
            if let Some(requested) = target.requested {
                body["requested"] = requested;
            }
            self.facts.targets.push(body);
        }
        self.facts
    }
}

fn relative(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn timed_out(data: &Value) -> bool {
    matches!(
        data["code"].as_str(),
        Some("grammar_parse_timeout" | "url_fetch_timeout" | "timeout")
    )
}

#[derive(Clone, Copy, Default)]
struct State {
    shown: bool,
    skipped: bool,
    error: bool,
}

impl State {
    fn leaf(data: &Value) -> Self {
        let skipped = timed_out(data)
            || matches!(
                data["kind"].as_str(),
                Some(super::AMBIGUOUS_SYMBOL_KIND | "json_keys")
            );
        let error = data["success"] == false;
        let shown = !skipped && !error;
        Self {
            shown,
            skipped: skipped || (shown && data["complete"] == false),
            error: error && !skipped,
        }
    }

    fn merge(&mut self, other: Self) {
        self.shown |= other.shown;
        self.skipped |= other.skipped;
        self.error |= other.error;
    }

    fn status(self) -> &'static str {
        match (self.shown, self.skipped || self.error, self.error) {
            (true, true, _) => "partial",
            (true, false, _) => "shown",
            (false, _, true) => "error",
            (false, _, false) => "skipped",
        }
    }
}

#[derive(Default)]
struct TargetResult {
    state: State,
    files: Vec<FileResult>,
    by_path: BTreeMap<String, usize>,
}

struct FileResult {
    path: String,
    state: State,
    symbols: Vec<Value>,
}

impl FileResult {
    fn into_value(self) -> Value {
        json!({"path":self.path, "status":self.state.status(), "symbols":self.symbols})
    }
}

impl TargetResult {
    fn add(
        &mut self,
        path: &str,
        data: &Value,
        state: State,
        remaining: &mut usize,
        omitted: &mut usize,
    ) {
        let index = if let Some(&index) = self.by_path.get(path) {
            index
        } else {
            let overhead = b"{\"path\":,\"status\":\"shown\",\"symbols\":[]}".len();
            if path.len() > *remaining || !pay(remaining, overhead + encoded(&path)) {
                *omitted += 1;
                return;
            }
            let index = self.files.len();
            self.by_path.insert(path.to_owned(), index);
            self.files.push(FileResult {
                path: path.to_owned(),
                state: State::default(),
                symbols: Vec::new(),
            });
            index
        };
        let file = &mut self.files[index];
        file.state.merge(state);
        if !state.shown {
            return;
        }
        let (Some(kind), Some(name)) = (data["kind"].as_str(), data["name"].as_str()) else {
            return;
        };
        if name.len().saturating_add(kind.len()) > *remaining {
            *omitted += 1;
            return;
        }
        let mut symbol = json!({"kind":kind, "name":name});
        for (from, to) in [("start_line", "startLine"), ("end_line", "endLine")] {
            if let Some(line) = data["range"][from].as_u64() {
                symbol[to] = json!(line);
            }
        }
        if pay(remaining, encoded(&symbol) + 1) {
            file.symbols.push(symbol);
        } else {
            *omitted += 1;
        }
    }
}
