use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, HashSet};

pub(crate) mod capture;
use std::ops::Range as Span;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde::Serialize;

use super::url_resolution::resolve_file_or_url;
use crate::commands::read::{handle_github_zoom, is_github_read_target};
use crate::commands::symbol_render::{
    build_container_outline, might_have_container_members, qualified_symbol_name_with_separator,
    render_container_member_menu, should_return_member_menu, symbol_kind_string,
};
use crate::context::AppContext;
use crate::edit::line_col_to_byte;
use crate::language::{HeadingAnchor, LanguageProvider};
use crate::lsp_hints;
use crate::parser::{detect_language, json_document_value, node_text, FileParser, LangId};
use crate::protocol::{RawRequest, Response};
use crate::revision_read::RevisionSession;
use crate::symbols::{Range, Symbol, SymbolKind, SymbolMatch};
use crate::url_fetch::is_http_url;

mod declaration_name;
mod definition_hint;
mod swift;

/// A reference to a called/calling function.
#[derive(Debug, Clone, Serialize)]
pub struct CallRef {
    pub name: String,
    /// 1-based line number of the call reference.
    pub line: u32,
    /// Number of later call sites with the same callee or caller name merged into this entry.
    #[serde(skip_serializing_if = "is_zero")]
    pub extra_count: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn dedupe_call_refs_by_name(calls: Vec<CallRef>) -> Vec<CallRef> {
    let mut index_by_name: HashMap<String, usize> = HashMap::new();
    let mut deduped: Vec<CallRef> = Vec::new();

    for call in calls {
        if let Some(index) = index_by_name.get(&call.name).copied() {
            deduped[index].extra_count = deduped[index]
                .extra_count
                .saturating_add(call.extra_count.saturating_add(1));
        } else {
            index_by_name.insert(call.name.clone(), deduped.len());
            deduped.push(call);
        }
    }

    deduped
}

/// Annotations describing file-scoped call relationships.
#[derive(Debug, Clone, Serialize)]
pub struct Annotations {
    pub calls_out: Vec<CallRef>,
    pub called_by: Vec<CallRef>,
    /// Call sites in the body without a locally declared or imported callee.
    #[serde(skip_serializing_if = "is_zero")]
    pub other_calls: u32,
}

/// Response payload for the zoom command.
#[derive(Debug, Clone, Serialize)]
pub struct ZoomResponse {
    pub name: String,
    pub kind: String,
    pub range: Range,
    pub content: String,
    pub context_before: Vec<String>,
    pub context_after: Vec<String>,
    pub annotations: Annotations,
}

/// The text of a file and where its lines start. The table is built when lines
/// are first shown, once for all the lookups in the file.
struct ZoomSource<'a> {
    text: Cow<'a, str>,
    line_starts: OnceCell<Vec<usize>>,
}

impl<'a> ZoomSource<'a> {
    fn new(text: impl Into<Cow<'a, str>>) -> Self {
        Self {
            text: text.into(),
            line_starts: OnceCell::new(),
        }
    }

    fn line_starts(&self) -> &[usize] {
        self.line_starts.get_or_init(|| {
            #[cfg(test)]
            ZOOM_LINE_TABLES.with(|count| count.set(count.get() + 1));
            // What follows the last line break is a line only when it holds
            // text, as for `str::lines`.
            std::iter::once(0)
                .chain(memchr::memchr_iter(b'\n', self.text.as_bytes()).map(|at| at + 1))
                .filter(|start| *start < self.text.len())
                .collect()
        })
    }

    fn line_count(&self) -> usize {
        self.line_starts().len()
    }

    /// The lines at `span`, without their line breaks.
    fn lines(&self, span: Span<usize>) -> Vec<&str> {
        let starts = self.line_starts();
        span.map(|index| {
            let end = starts.get(index + 1).copied().unwrap_or(self.text.len());
            let line = &self.text[starts[index]..end];
            line.strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line)
        })
        .collect()
    }

    /// Up to `count` lines before line `start`.
    fn lines_before(&self, start: usize, count: usize) -> Vec<String> {
        let lines = self.lines(start.saturating_sub(count)..start);
        lines.into_iter().map(str::to_string).collect()
    }

    /// Up to `count` lines after line `end`.
    fn lines_after(&self, end: usize, count: usize) -> Vec<String> {
        let last = (end + 1).saturating_add(count).min(self.line_count());
        let lines = self.lines(end + 1..last);
        lines.into_iter().map(str::to_string).collect()
    }

    /// The lines from `start` through `end`, or through the last line when the
    /// file ends before.
    fn body(&self, start: usize, end: usize) -> String {
        self.lines(start..(end + 1).min(self.line_count()))
            .join("\n")
    }
}

/// A file that a re-export led to, as the call first read it.
struct FollowedSource {
    stat: crate::search_state::request_files::FileStat,
    source: Rc<ZoomSource<'static>>,
}

fn zoom_line_starts(source: &str) -> Vec<usize> {
    #[cfg(test)]
    ZOOM_COORD_BYTES_SCANNED.with(|count| count.set(count.get() + source.len()));
    let mut starts = vec![0];
    for (index, byte) in source.bytes().enumerate() {
        if byte == b'\n' && index + 1 < source.len() {
            starts.push(index + 1);
        }
    }
    starts
}

fn zoom_line_col_to_byte(source: &str, starts: &[usize], line: u32, col: u32) -> usize {
    #[cfg(test)]
    ZOOM_INDEXED_OFFSET_LOOKUPS.with(|count| count.set(count.get() + 1));
    let Some(&start) = starts.get(line as usize) else {
        return source.len();
    };
    let next = starts
        .get(line as usize + 1)
        .copied()
        .unwrap_or(source.len());
    let segment = &source[start..next];
    let text = segment
        .strip_suffix("\r\n")
        .or_else(|| segment.strip_suffix('\n'))
        .unwrap_or(segment);
    #[cfg(test)]
    ZOOM_COORD_BYTES_SCANNED.with(|count| count.set(count.get() + text.len()));
    start + (col as usize).min(text.len())
}

#[cfg(test)]
thread_local! {
    static ZOOM_BODY_JOIN_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_INDEXED_OFFSET_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_COORD_BYTES_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_CALL_NAME_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_ENRICHMENT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_JSON_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_FOLLOWED_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ZOOM_LINE_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LEGACY_ZOOM_PARSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Files a multi-target zoom already resolved and read, keyed by the target's
/// `file` string, plus analyses shared by the selectors in one request.
#[derive(Default)]
struct ZoomTargetMemo<'a> {
    files: HashMap<String, (PathBuf, ZoomInput)>,
    analysis: ZoomAnalysisMemo,
    /// The git revision every target is read at, when the call passed `ref`.
    revision: Option<&'a RevisionSession>,
}

mod document;

enum ZoomInput {
    Source(ZoomSource<'static>),
    Document(super::document::Outcome, super::document::scans::Notice),
}

#[derive(Default)]
struct ZoomAnalysisMemo {
    enrichments: HashMap<PathBuf, ZoomEnrichment>,
    // Use the same key as the read cache. Two aliases may have been read at
    // different times, so never use a tree from another source snapshot.
    json: HashMap<String, JsonZoomParse>,
    url_json_keys: HashMap<String, super::url_output::JsonKeys>,
    followed: HashMap<PathBuf, FollowedSource>,
    swift_trees: HashMap<String, tree_sitter::Tree>,
    batch_entry: Option<usize>,
    last_url_heading_misses: HashMap<String, (PathBuf, usize)>,
}

impl ZoomAnalysisMemo {
    /// The text of the file at `path`, which a re-export led to. `None` when it
    /// cannot be read. Every lookup opens the file, which checks that the call
    /// may read it, but reads it again only when it changed since the last one:
    /// the lines shown must be those of the file that names the symbol now.
    fn followed_source(&mut self, path: &Path) -> Option<Rc<ZoomSource<'static>>> {
        use crate::search_state::request_files::FileStat;
        let opened = aft_base::call_places::open(path).ok()?;
        let stat = opened
            .metadata()
            .ok()
            .map(|metadata| FileStat::of(&metadata))
            .filter(|stat| stat.modified.is_some());
        if let Some(known) = self.followed.get(path) {
            if Some(known.stat) == stat {
                return Some(Rc::clone(&known.source));
            }
        }
        #[cfg(test)]
        ZOOM_FOLLOWED_READS.with(|count| count.set(count.get() + 1));
        let source = Rc::new(ZoomSource::new(std::io::read_to_string(opened).ok()?));
        if let Some(stat) = stat {
            let source = Rc::clone(&source);
            self.followed
                .insert(path.to_path_buf(), FollowedSource { stat, source });
        }
        Some(source)
    }
}

type JsonZoomParse = Result<(tree_sitter::Tree, LangId), crate::error::AftError>;

struct ZoomEnrichment {
    symbols: std::sync::Arc<Vec<Symbol>>,
    local_names: HashSet<String>,
    imported_bindings: HashSet<String>,
    source: String,
    tree: tree_sitter::Tree,
    calls: Vec<RawCall>,
    calls_by_name: HashMap<String, Vec<usize>>,
    line_starts: Vec<usize>,
}

struct RawCall {
    name: String,
    full_callee: String,
    line: u32,
    start_byte: usize,
    end_byte: usize,
}

fn index_calls_by_name(calls: &[RawCall]) -> HashMap<String, Vec<usize>> {
    // The preorder walk visits each call before its children and visits siblings
    // in source order. Equal byte starts therefore keep their original order.
    debug_assert!(calls.is_sorted_by_key(|call| call.start_byte));
    let mut by_name = HashMap::<String, Vec<usize>>::new();
    for (index, call) in calls.iter().enumerate() {
        by_name.entry(call.name.clone()).or_default().push(index);
    }
    by_name
}

fn zoom_parse_source(
    path: &Path,
    source: &str,
) -> Result<(tree_sitter::Tree, LangId), crate::error::AftError> {
    #[cfg(test)]
    if LEGACY_ZOOM_PARSE.with(|legacy| legacy.get()) {
        return FileParser::new().parse_cloned(path);
    }
    let lang = crate::parser::detect_language_from_source(path, source)
        .or_else(|| {
            crate::parser::dynamic_language_for_extension(path, cfg!(feature = "wasm-grammars"))
        })
        .ok_or_else(|| crate::error::AftError::InvalidRequest {
            message: format!("unsupported file extension: {}", path.display()),
        })?;
    // Zoom already read these bytes. Parse the displayed source, not a second
    // disk snapshot that can differ if an editor saves during the request.
    #[cfg(test)]
    if lang == LangId::Json {
        ZOOM_JSON_PARSES.with(|count| count.set(count.get() + 1));
    }
    Ok((FileParser::parse_source(path, source, lang)?, lang))
}

/// Collect explicit bindings using the existing import parsers. No module
/// resolution is needed to recognize an imported callee or namespace receiver.
fn imported_call_bindings(source: &str, tree: &tree_sitter::Tree, lang: LangId) -> HashSet<String> {
    use crate::imports::{specifier_local_name, ImportForm, ImportKind};

    let mut bindings = HashSet::new();
    for import in crate::imports::parse_imports(source, tree, lang).imports {
        match &import.form {
            ImportForm::Es {
                default_import,
                namespace_import,
                named,
                type_only,
                ..
            } if !type_only => {
                bindings.extend(default_import.iter().cloned());
                bindings.extend(namespace_import.iter().cloned());
                bindings.extend(
                    named
                        .iter()
                        .filter(|name| !name.trim_start().starts_with("type "))
                        .map(|name| specifier_local_name(name).to_string()),
                );
            }
            ImportForm::Python { from_import, named } => {
                for name in named {
                    let local = specifier_local_name(name);
                    // `import os.path` binds `os`; an alias or `from` import
                    // binds the local specifier itself instead.
                    let local = if !from_import && !name.contains(" as ") {
                        local.split('.').next().unwrap_or(local)
                    } else {
                        local
                    };
                    if local != "*" {
                        bindings.insert(local.to_string());
                    }
                }
            }
            ImportForm::RustUse { .. } => {
                bindings.extend(crate::callgraph::rust_import_local_names(&import));
            }
            ImportForm::Es { .. } => {}
            _ if import.kind != ImportKind::Type => {
                bindings.extend(import.default_import.iter().cloned());
                bindings.extend(import.namespace_import.iter().cloned());
                bindings.extend(
                    import
                        .names
                        .iter()
                        .map(|name| specifier_local_name(name).to_string()),
                );
            }
            _ => {}
        }
    }
    bindings.remove("_");
    bindings
}

fn is_followable_call(call: &RawCall, enrichment: &ZoomEnrichment) -> bool {
    if enrichment.local_names.contains(&call.name) {
        return true;
    }
    // Match the binding at the start of a callee, not its method's short name:
    // `fs.readFile` is imported through `fs`, but `ordinary.readFile` is not.
    let binding_end = call
        .full_callee
        .find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
        .unwrap_or(call.full_callee.len());
    // A method on an imported function's return value is not a member of the
    // import itself: keep `fs.readFile`, but summarize `fs.readFile().trim`.
    // The inner imported call is extracted separately and remains followable.
    !call.full_callee.contains('(')
        && enrichment
            .imported_bindings
            .contains(&call.full_callee[..binding_end])
}

fn resolve_zoom_file(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
    revision: Option<&RevisionSession>,
    scan_params: &serde_json::Value,
) -> Result<(PathBuf, ZoomInput), Response> {
    let path = match revision {
        Some(revision) => {
            if is_http_url(file) {
                return Err(Response::error(
                    &req.id,
                    "invalid_request",
                    "zoom: 'ref' reads repository files; a URL has no git revision",
                ));
            }
            ctx.validate_revision_read_path(&req.id, req.session(), Path::new(file))?;
            revision.materialize(req, ctx, Path::new(file), file)?
        }
        None => {
            let (path, _) = resolve_file_or_url(req, ctx, file).map_err(|response| {
                if response.data["code"] == "path_not_found" {
                    zoom_file_not_found(&req.id, file)
                } else {
                    response
                }
            })?;
            path
        }
    };
    if !path.exists() {
        return Err(zoom_file_not_found(&req.id, file));
    }

    #[cfg(test)]
    ZOOM_FILE_READS.with(|count| count.set(count.get() + 1));
    if let Some(input) = super::document::probe_named(&path, true, ctx.config().documents_scans) {
        crate::run_tool_call::read_trace::note_file(input.size);
        let config = ctx.config();
        let root = crate::root_cache::cache_root(&config);
        if matches!(input.format, aft_documents::Format::Unsupported(_)) {
            if let Some(response) = input.conversion_response(&root, &req.id) {
                return Err(response);
            }
        } else {
            let (outcome, scans) = input.resolve_open(
                &root,
                &ctx.storage_dir(),
                super::document::deadline(),
                config.documents_scans,
                req.session(),
                ctx.app().subc_connection_file(),
                |text| {
                    if let Some(targets) = req
                        .params
                        .get("targets")
                        .and_then(serde_json::Value::as_array)
                    {
                        // A batch can name the same PDF more than once. Give the
                        // whole batch one view of its lines, not one per selector.
                        let mut pages = Vec::new();
                        for (index, target) in targets.iter().enumerate() {
                            if let Ok((target_file, symbols, _)) = zoom_target_fields(target, index)
                            {
                                if target_file == file {
                                    pages.extend(document::selected_pages(
                                        &serde_json::json!({"symbols": symbols}),
                                        text,
                                    ));
                                }
                            }
                        }
                        pages.sort_unstable();
                        pages.dedup();
                        pages
                    } else {
                        document::selected_pages(scan_params, text)
                    }
                },
            );
            return Ok((path, ZoomInput::Document(outcome, scans)));
        }
    }
    crate::parser::downloaded::check_file_size(&path).map_err(|error| {
        crate::data_layer::grammar::error_response_for_path(&req.id, &error, &path)
    })?;
    let read = if crate::grammar::manifest_for_path(&path).is_some() {
        crate::parser::read_source(&path)
    } else {
        crate::bounded_io::read_to_string(&path)
    };
    let source = read.map_err(|error| {
        Response::error(
            &req.id,
            "file_not_found",
            deterministic_zoom_refusal(
                format!("cannot read {file}: {error}"),
                "Choose a readable `target`.",
            ),
        )
    })?;
    crate::run_tool_call::read_trace::note_file(source.len() as u64);
    Ok((path, ZoomInput::Source(ZoomSource::new(source))))
}

fn zoom_file_not_found(id: &str, file: &str) -> Response {
    Response::error(
        id,
        "file_not_found",
        deterministic_zoom_refusal(
            format!("file not found: {file}"),
            "Set `target` to an existing file path or a reachable HTTP/HTTPS URL.",
        ),
    )
}

fn zoom_one_target_response(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
    symbol: &str,
    context_lines: usize,
    include_callgraph: bool,
    memo: &mut ZoomTargetMemo,
) -> Response {
    if is_github_read_target(file) {
        if memo.revision.is_some() {
            return github_revision_refusal(req);
        }
        return handle_github_zoom(req, ctx, file, symbol);
    }
    if !memo.files.contains_key(file) {
        match resolve_zoom_file(
            req,
            ctx,
            file,
            memo.revision,
            &serde_json::json!({"symbols": [symbol]}),
        ) {
            Ok(resolved) => {
                memo.files.insert(file.to_string(), resolved);
            }
            Err(resp) => return resp,
        }
    }
    let (path, source) = &memo.files[file];
    let source = match source {
        ZoomInput::Source(source) => source,
        ZoomInput::Document(outcome, scans) => {
            return document::one(req, file, path, outcome, symbol, scans)
        }
    };

    zoom_one_symbol(
        req,
        ctx,
        path,
        file,
        source,
        symbol,
        context_lines,
        include_callgraph,
        &mut memo.analysis,
    )
}

fn serialize_zoom_target_response(req: &RawRequest, response: Response) -> serde_json::Value {
    serde_json::to_value(&response).unwrap_or_else(|error| {
        serde_json::to_value(Response::error(
            &req.id,
            "internal_error",
            format!("zoom: failed to serialize target response: {error}"),
        ))
        .expect("serializing Response::error should not fail")
    })
}

/// Why one `targets` entry cannot be zoomed: the refusal text plus the label
/// and symbol name its per-target error line is rendered under.
struct InvalidZoomTarget {
    label: String,
    name: String,
    message: String,
}

fn zoom_target_fields(
    target: &serde_json::Value,
    index: usize,
) -> Result<(&str, &serde_json::Value, &str), InvalidZoomTarget> {
    let obj = target.as_object();
    let index = obj
        .and_then(|obj| obj.get("batch_index"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(index);
    let field = |key: &str| {
        obj.and_then(|obj| obj.get(key))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
    };
    let label = obj
        .and_then(|obj| obj.get("target_label").or_else(|| obj.get("targetLabel")))
        .and_then(|value| value.as_str())
        .filter(|label| !label.trim().is_empty());
    let file = field("file");
    let symbols = obj.and_then(|obj| obj.get("symbols").or_else(|| obj.get("symbol")));
    let invalid = |message: String| InvalidZoomTarget {
        label: label.or(file).unwrap_or("(no path)").to_string(),
        name: symbols
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
        message,
    };
    let Some(file) = file else {
        return Err(invalid(deterministic_zoom_refusal(
            format!("zoom: batch[{index}].target must be a non-empty string"),
            "Provide a file path for every target.",
        )));
    };
    let has_name =
        |value: &serde_json::Value| value.as_str().is_some_and(|name| !name.trim().is_empty());
    let Some(symbols) = symbols.filter(|value| {
        has_name(value)
            || value
                .as_array()
                .is_some_and(|values| values.iter().any(has_name))
    }) else {
        return Err(invalid(deterministic_zoom_refusal(
            format!("zoom: batch[{index}].symbols must be a non-empty string or an array of non-empty strings"),
            "Provide a symbol name for every target.",
        )));
    };
    Ok((file, symbols, label.unwrap_or(file)))
}

/// In a confined call, refuse a target the call may not read before anything
/// resolves, fetches or parses it. `label` is the caller's own spelling.
fn refuse_unreadable_target(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
    label: &str,
) -> Result<(), Response> {
    use crate::context::confinement;
    if let Some(deny) = aft_base::read_deny::current().filter(|deny| deny.rule_filter().is_some()) {
        let path = ctx.resolve_relative_path(Path::new(file));
        if !is_http_url(file)
            && !aft_base::network_share::outside_allowance(&path)
            && (excluded_read_paths(req).any(|excluded| excluded == path)
                || deny.leaves_out_target(&path))
        {
            return Err(Response::error(
                &req.id,
                "access_declined",
                "Permission denied.",
            ));
        }
    }
    if !confinement::active() {
        return Ok(());
    }
    confinement::check_input(ctx, &req.id, req.session(), file).map_err(|response| {
        if response.data["code"] == "path_outside_confined_root" {
            confinement::refusal(&req.id, Path::new(label))
        } else {
            response
        }
    })
}

/// A lookup of one target answers with these refusals themselves, not with a
/// batch that holds them.
fn refuses_whole_lookup(response: &Response) -> bool {
    matches!(
        response.data["code"].as_str(),
        Some("denied_floor" | "path_outside_confined_root")
    )
}

fn zoom_target_symbol_names(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
    symbols: &serde_json::Value,
    memo: &mut ZoomTargetMemo,
) -> Result<Vec<String>, Response> {
    let target_req = RawRequest {
        id: req.id.clone(),
        command: req.command.clone(),
        lsp_hints: req.lsp_hints.clone(),
        session_id: req.session_id.clone(),
        params: serde_json::json!({ "symbols": symbols }),
    };
    if is_github_read_target(file) {
        return github_zoom_selector(&target_req).map(|selector| vec![selector]);
    }
    if !memo.files.contains_key(file) {
        memo.files.insert(
            file.to_string(),
            resolve_zoom_file(req, ctx, file, memo.revision, &target_req.params)?,
        );
    }
    // A fetched URL's cache path carries its actual document language. Parsing
    // before resolution would split comma-bearing headings at extensionless URLs.
    let (path, input) = &memo.files[file];
    capture::resolved_target(path);
    let lang = match input {
        ZoomInput::Source(_) => detect_language(path),
        ZoomInput::Document(..) => Some(LangId::Markdown),
    };
    let names = parse_zoom_symbol_names(&target_req.params, lang)?;
    if names.is_empty() {
        return Err(Response::error(
            &req.id,
            "invalid_request",
            deterministic_zoom_refusal(
                "zoom: missing required batch entry 'symbols'",
                "Provide `batch: [{ target, symbols }]` for the lookup.",
            ),
        ));
    }
    Ok(names)
}

fn handle_zoom_targets(
    req: &RawRequest,
    ctx: &AppContext,
    targets: &[serde_json::Value],
    context_lines: usize,
    include_callgraph: bool,
    revision: Option<&RevisionSession>,
) -> Response {
    if targets.is_empty() {
        return Response::error(
            &req.id,
            "invalid_request",
            deterministic_zoom_refusal(
                "zoom: 'batch' must be a non-empty array",
                "Pass a non-empty `batch` array of `{ target, symbols }` entries.",
            ),
        );
    }

    // An unusable entry (no file or no symbol) becomes its own error line so
    // the rest of the batch still answers. The whole call is refused only
    // when no entry is usable, because then there is nothing to return.
    let mut entries = Vec::with_capacity(targets.len());
    let mut gaps = Vec::new();
    let mut first_refusal: Option<String> = None;
    let mut any_usable = false;
    let mut memo = ZoomTargetMemo {
        revision,
        ..ZoomTargetMemo::default()
    };
    for (index, target) in targets.iter().enumerate() {
        capture::batch_target(index, target, entries.len());
        match zoom_target_fields(target, index) {
            Ok((file, symbols, target_label)) => {
                any_usable = true;
                let names = refuse_unreadable_target(req, ctx, file, target_label)
                    .and_then(|()| zoom_target_symbol_names(req, ctx, file, symbols, &mut memo));
                match names {
                    Ok(names) => {
                        capture::parsed(file, &names);
                        crate::run_tool_call::read_trace::note_symbols(names.len());
                        for name in names {
                            capture::leaf(entries.len());
                            memo.analysis.batch_entry = Some(entries.len());
                            let mut response = zoom_one_target_response(
                                req,
                                ctx,
                                file,
                                &name,
                                context_lines,
                                include_callgraph,
                                &mut memo,
                            );
                            crate::tool_progress::report();
                            if matches!(
                                response.data["code"].as_str(),
                                Some("grammar_unavailable" | "grammar_parse_timeout")
                            ) {
                                let mut gap = response.data.clone();
                                gap["path"] = file.into();
                                response.data["gaps"] = serde_json::json!([gap.clone()]);
                                gaps.push(gap);
                            }
                            // An access ask must reach the host unchanged so it
                            // can ask and retry; inside one batch entry nobody
                            // would see it.
                            // One explicit file also keeps its direct floor refusal.
                            if crate::access_policy::is_access_request(&response)
                                || (targets.len() == 1 && refuses_whole_lookup(&response))
                            {
                                return response;
                            }
                            entries.push(serde_json::json!({
                                "targetLabel": target_label,
                                "name": name,
                                "response": serialize_zoom_target_response(req, response),
                            }));
                        }
                    }
                    Err(mut response) => {
                        if matches!(
                            response.data["code"].as_str(),
                            Some("grammar_unavailable" | "grammar_parse_timeout")
                        ) {
                            let mut gap = response.data.clone();
                            gap["path"] = file.into();
                            response.data["gaps"] = serde_json::json!([gap.clone()]);
                            gaps.push(gap);
                        }
                        if crate::access_policy::is_access_request(&response)
                            || (targets.len() == 1 && refuses_whole_lookup(&response))
                        {
                            return response;
                        }
                        // Keep outside-root historical authorization failures
                        // at call scope; floor refusals remain target-local.
                        if revision.is_some()
                            && matches!(
                                response.data.get("code").and_then(|value| value.as_str()),
                                Some("path_outside_root")
                            )
                        {
                            return response;
                        }
                        entries.push(serde_json::json!({
                            "targetLabel": target_label,
                            "name": symbols.as_str().map(str::to_string).unwrap_or_else(|| symbols.to_string()),
                            "response": serialize_zoom_target_response(req, response),
                        }));
                    }
                }
            }
            Err(invalid) => {
                let response = Response::error(&req.id, "invalid_request", invalid.message.clone());
                first_refusal.get_or_insert(invalid.message);
                entries.push(serde_json::json!({
                    "targetLabel": invalid.label,
                    "name": invalid.name,
                    "response": serialize_zoom_target_response(req, response),
                }));
            }
        }
        capture::batch_target_end(entries.len());
    }
    if !any_usable {
        if let Some(message) = first_refusal {
            return Response::error(&req.id, "invalid_request", message);
        }
    }

    append_batch_url_heading_lists(ctx, &memo.analysis, &mut entries);
    let has_ambiguity = entries
        .iter()
        .any(|entry| entry["response"]["kind"] == AMBIGUOUS_SYMBOL_KIND);
    let mut response = Response::success(
        &req.id,
        serde_json::json!({
            "targets": entries,
        }),
    );
    if has_ambiguity || !gaps.is_empty() {
        response.data["complete"] = false.into();
    }
    if !gaps.is_empty() {
        response.data["text"] = gaps
            .iter()
            .filter_map(|gap| gap["message"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .into();
        response.data["gaps"] = serde_json::json!(gaps);
    }
    response
}

/// Merge a top-level file lookup into the target batch without parsing it yet.
/// The target handler normalizes the original string or array once, after URL
/// resolution, so headings and explicit array entries keep their boundaries.
fn same_file_zoom_targets(req: &RawRequest, file: &str) -> Vec<serde_json::Value> {
    let label = req
        .params
        .get("target_label")
        .and_then(|value| value.as_str())
        .filter(|label| !label.trim().is_empty())
        .unwrap_or(file);
    let symbols = req
        .params
        .get("symbols")
        .or_else(|| req.params.get("symbol"))
        .cloned()
        .unwrap_or_else(|| serde_json::Value::String(String::new()));
    vec![serde_json::json!({ "file": file, "symbols": symbols, "target_label": label })]
}

/// Handle a `zoom` request.
///
/// Expects either `file` plus `symbol`/`symbols`, or a cross-file `targets` array,
/// with optional `context_lines` (default 3). Resolves the symbol, extracts body +
/// context, and walks ASTs for call annotations. For code files, top-level commas and
/// whitespace in `symbol`/`symbols` strings separate same-file lookups; nested
/// signature text stays intact.
pub fn handle_zoom(req: &RawRequest, ctx: &AppContext) -> Response {
    let _fetch_temp = super::url_resolution::FetchTempScope::enter();
    capture::run(req, ctx, || {
        let mut response = super::document::scans::with_budget(|| {
            super::url_output::cap_zoom_response(req, ctx, handle_zoom_inner(req, ctx))
        });
        if response.success && aft_documents::SCANS_SUPPORTED {
            document::warn_once(&mut response.data);
        }
        response
    })
}

fn handle_zoom_inner(req: &RawRequest, ctx: &AppContext) -> Response {
    let Some(reference) = crate::revision_read::requested_ref(req) else {
        return finalize_zoom_read_paths(req, ctx, zoom_at(req, ctx, None), None);
    };
    let has_url = ["file", "url"]
        .into_iter()
        .filter_map(|key| req.params.get(key).and_then(|value| value.as_str()))
        .any(is_http_url)
        || req
            .params
            .get("targets")
            .and_then(|value| value.as_array())
            .is_some_and(|targets| {
                targets.iter().any(|target| {
                    target
                        .get("file")
                        .and_then(|value| value.as_str())
                        .is_some_and(is_http_url)
                })
            });
    if has_url {
        return Response::error(
            &req.id,
            "invalid_request",
            "zoom: 'ref' reads repository files; a URL has no git revision",
        );
    }
    // The revision is resolved once and every file of the call is read at it.
    let anchor = req
        .params
        .get("file")
        .and_then(|v| v.as_str())
        .or_else(|| {
            req.params
                .get("targets")
                .and_then(|targets| targets.as_array())
                .and_then(|targets| {
                    targets
                        .iter()
                        .find_map(|target| target.get("file").and_then(|v| v.as_str()))
                })
        })
        .filter(|file| !file.trim().is_empty())
        .map(Path::new);
    let session = match RevisionSession::open(req, ctx, reference, anchor) {
        Ok(session) => session,
        Err(refusal) => return refusal,
    };
    let mut response =
        finalize_zoom_read_paths(req, ctx, zoom_at(req, ctx, Some(&session)), Some(&session));
    capture::use_logical_paths(&session);
    session.annotate(&mut response);
    response
}

/// Keep file identities in structured data so hosts can hold text until every
/// source is authorized. When a source is denied, replace the entire affected
/// lookup with a permission error, including ambiguity signatures and member
/// menus rather than only its body.
fn finalize_zoom_read_paths(
    req: &RawRequest,
    ctx: &AppContext,
    mut response: Response,
    revision: Option<&RevisionSession>,
) -> Response {
    let excluded = excluded_read_paths(req).collect();
    let manifest_paths = super::read_manifest::ReadManifestPaths::for_context(ctx);
    match finalize_zoom_read_data(
        req,
        ctx,
        &mut response.data,
        revision,
        &excluded,
        &manifest_paths,
    ) {
        Ok(_) => response,
        Err(refusal) => refusal,
    }
}

/// The files a plugin leaves out after its own read rules refused them. An
/// agent can't set this field.
fn excluded_read_paths(req: &RawRequest) -> impl Iterator<Item = PathBuf> + '_ {
    req.params
        .get("_exclude_read_paths")
        .filter(|_| super::read_manifest::accepts_host_exclusions())
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(PathBuf::from)
}

fn finalize_zoom_read_data(
    req: &RawRequest,
    ctx: &AppContext,
    data: &mut serde_json::Value,
    revision: Option<&RevisionSession>,
    excluded: &HashSet<PathBuf>,
    manifest_paths: &super::read_manifest::ReadManifestPaths,
) -> Result<BTreeSet<PathBuf>, Response> {
    let mut files = BTreeSet::new();
    let mut refused = false;
    for key in ["targets", "symbols"] {
        if let Some(entries) = data.get_mut(key).and_then(serde_json::Value::as_array_mut) {
            for entry in entries {
                if let Some(inner) = entry.get_mut("response") {
                    match finalize_zoom_read_data(
                        req,
                        ctx,
                        inner,
                        revision,
                        excluded,
                        manifest_paths,
                    ) {
                        Ok(inner_files) => files.extend(inner_files),
                        // A followed source file that needs an access ask
                        // ends the whole zoom with that ask, so the host can
                        // ask and retry instead of seeing a refused entry.
                        Err(refusal) if crate::access_policy::is_access_request(&refusal) => {
                            return Err(refusal);
                        }
                        Err(refusal) => {
                            *inner = serialize_zoom_target_response(req, refusal);
                            refused = true;
                        }
                    }
                }
            }
        }
    }
    if refused && data.get("complete").is_some() {
        data["complete"] = false.into();
    }
    if let Some(paths) = data
        .get("content_files")
        .and_then(serde_json::Value::as_array)
    {
        for path in paths.iter().filter_map(serde_json::Value::as_str) {
            let path = PathBuf::from(path);
            files.insert(match revision {
                Some(revision) => revision.logical_path(&path).ok_or_else(|| {
                    Response::error(
                        &req.id,
                        "internal_error",
                        "zoom: cannot identify a revision source file",
                    )
                })?,
                None => path,
            });
        }
    }
    let manifest_files = manifest_paths.map_set(files.iter());
    if let Some(deny) = aft_base::read_deny::current().filter(|deny| deny.rule_filter().is_some()) {
        if manifest_files.iter().any(|file| deny.leaves_out(file)) {
            return Err(Response::error(
                &req.id,
                "access_declined",
                "Permission denied.",
            ));
        }
    }
    let excluded_manifest_files = manifest_paths.map_set(excluded.iter());
    if let Some(denied) = manifest_files
        .iter()
        .find(|file| excluded_manifest_files.contains(*file))
    {
        if aft_base::read_deny::current().is_some_and(|deny| deny.rule_filter().is_some()) {
            return Err(Response::error(
                &req.id,
                "access_declined",
                "Permission denied.",
            ));
        }
        return Err(Response::error(&req.id, "permission_denied", format!(
            "permission_denied: read for {} is denied by this session's permission rules (not a user choice)",
            denied.display(),
        )));
    }
    // Followed files must also satisfy the server's read floor; a host's
    // external-directory approval cannot override project confinement.
    for file in &files {
        ctx.validate_read_path(&req.id, req.session(), file)?;
    }
    data["content_files"] = serde_json::json!(manifest_files);
    Ok(files)
}

/// A GitHub discussion is not a repository file and has no git revision.
fn github_revision_refusal(req: &RawRequest) -> Response {
    Response::error(
        &req.id,
        "invalid_request",
        "zoom: 'ref' reads repository files; a GitHub issue or pull request has no git revision",
    )
}

/// Zoom with every file read at `revision` when one is given, otherwise from
/// the working tree (or the URL).
fn zoom_at(req: &RawRequest, ctx: &AppContext, revision: Option<&RevisionSession>) -> Response {
    let context_lines = req
        .params
        .get("context_lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(3) as usize;
    let include_callgraph = req
        .params
        .get("callgraph")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if let Some(targets_value) = req.params.get("targets") {
        let Some(targets) = targets_value.as_array() else {
            return Response::error(
                &req.id,
                "invalid_request",
                deterministic_zoom_refusal(
                    "zoom: 'batch' must be a non-empty array",
                    "Pass a non-empty `batch` array of `{ target, symbols }` entries.",
                ),
            );
        };
        let mut merged = Vec::with_capacity(targets.len() + 1);
        if let Some(file) = req
            .params
            .get("file")
            .or_else(|| req.params.get("url"))
            .and_then(|v| v.as_str())
            .filter(|file| !file.trim().is_empty())
        {
            merged.extend(same_file_zoom_targets(req, file));
        }
        merged.extend(targets.iter().cloned());
        return handle_zoom_targets(
            req,
            ctx,
            &merged,
            context_lines,
            include_callgraph,
            revision,
        );
    }

    let file = match req
        .params
        .get("file")
        .or_else(|| req.params.get("url"))
        .and_then(|v| v.as_str())
    {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                deterministic_zoom_refusal(
                    "zoom: missing required batch entry 'target'",
                    "Provide `batch: [{ target, symbols }]` to inspect.",
                ),
            );
        }
    };
    capture::single_target(file);
    if let Err(refusal) = refuse_unreadable_target(req, ctx, file, file) {
        return refusal;
    }

    if is_github_read_target(file) {
        if revision.is_some() {
            return github_revision_refusal(req);
        }
        let selector = match github_zoom_selector(req) {
            Ok(selector) => selector,
            Err(response) => return response,
        };
        capture::selector(&selector);
        crate::run_tool_call::read_trace::note_symbols(1);
        return handle_github_zoom(req, ctx, file, &selector);
    }

    let start_line = req
        .params
        .get("start_line")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let end_line = req
        .params
        .get("end_line")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);

    // Read source file early because both symbol mode and line-range mode need it.
    let (path, source) = match resolve_zoom_file(req, ctx, file, revision, &req.params) {
        Ok(file) => file,
        Err(resp) => return resp,
    };
    capture::resolved_target(&path);
    let source = match source {
        ZoomInput::Source(source) => source,
        ZoomInput::Document(outcome, scans) => {
            return document::target(req, file, &path, outcome, start_line, end_line, &scans)
        }
    };

    if is_http_url(file)
        && detect_language(&path) == Some(LangId::Json)
        && (start_line.is_some() || end_line.is_some())
    {
        return Response::error(
            &req.id,
            "invalid_request",
            if aft_base::tool_gate::reply_tool_available("outline") {
                "JSON URL zoom requires a top-level key in symbols; line ranges can select the entire JSON body. Use outline to list available keys, or narrow the URL with server-side filters."
            } else {
                "JSON URL zoom requires a top-level key in symbols; line ranges can select the entire JSON body. Narrow the URL with server-side filters."
            },
        );
    }

    // Line-range mode: read arbitrary lines without requiring a symbol.
    match (start_line, end_line) {
        (Some(start), Some(end)) => {
            if zoom_symbol_param(&req.params).is_some() {
                return Response::error(
                    &req.id,
                    "invalid_request",
                    deterministic_zoom_refusal(
                        "zoom: provide either 'symbol' OR ('start_line' and 'end_line'), not both",
                        "Remove one mode and keep only the arguments it requires.",
                    ),
                );
            }
            if start == 0 || end == 0 {
                return Response::error(
                    &req.id,
                    "invalid_request",
                    deterministic_zoom_refusal(
                        "zoom: 'start_line' and 'end_line' are 1-based and must be >= 1",
                        "Use positive 1-based line numbers.",
                    ),
                );
            }
            if end < start {
                return Response::error(
                    &req.id,
                    "invalid_request",
                    deterministic_zoom_refusal(
                        format!("zoom: end_line {end} must be >= start_line {start}"),
                        "Use an end line at or after the start line.",
                    ),
                );
            }
            let line_count = source.line_count();
            if line_count == 0 {
                return Response::error(
                    &req.id,
                    "invalid_request",
                    deterministic_zoom_refusal(
                        format!("zoom: {file} is empty"),
                        "Choose a non-empty file or inspect a different path.",
                    ),
                );
            }

            let start_idx = start - 1;
            // Clamp end_line to file length (same as batch edits)
            let clamped_end = end.min(line_count);
            let end_idx = clamped_end - 1;
            if start_idx >= line_count {
                return Response::error(
                    &req.id,
                    "invalid_request",
                    deterministic_zoom_refusal(
                        format!(
                            "zoom: start_line {start} is past end of {file} ({line_count} lines)"
                        ),
                        "Choose a start line inside the file.",
                    ),
                );
            }

            capture::line_range(start, end);
            let lines = source.lines(start_idx..clamped_end);
            let content = lines.join("\n");
            crate::run_tool_call::read_trace::note_symbols(0);
            let context_before = source.lines_before(start_idx, context_lines);
            let context_after = source.lines_after(end_idx, context_lines);
            let end_col = lines[lines.len() - 1].chars().count() as u32;

            let mut response = Response::success(
                &req.id,
                serde_json::json!({
                    "name": format!("lines {}-{}", start, clamped_end),
                    "kind": "lines",
                    "range": {
                        "start_line": start,  // already 1-based from user input
                        "start_col": 1,
                        "end_line": clamped_end,
                        "end_col": end_col + 1,
                    },
                    "content": content,
                    "content_files": if is_http_url(file) { vec![] } else { vec![path.clone()] },
                    "context_before": context_before,
                    "context_after": context_after,
                    "annotations": {
                        "calls_out": [],
                        "called_by": [],
                    },
                }),
            );
            if is_http_url(file) {
                super::url_output::disclose_download(&path, &mut response);
            }
            return response;
        }
        (Some(_), None) | (None, Some(_)) => {
            return Response::error(
                &req.id,
                "invalid_request",
                deterministic_zoom_refusal(
                    "zoom: provide both 'start_line' and 'end_line' for line-range mode",
                    if aft_base::tool_gate::reply_tool_available("read") {
                        "Use `symbols` in a `batch` entry for a symbol lookup, or read the local file."
                    } else {
                        "Use `symbols` in a `batch` entry for a symbol lookup."
                    },
                ),
            );
        }
        (None, None) => {}
    }

    let lang = detect_language(&path);
    let symbol_names = match parse_zoom_symbol_names(&req.params, lang) {
        Ok(names) => names,
        Err(resp) => return resp,
    };
    capture::parsed(file, &symbol_names);
    crate::run_tool_call::read_trace::note_symbols(symbol_names.len());

    if symbol_names.is_empty() {
        return Response::error(
            &req.id,
            "invalid_request",
            deterministic_zoom_refusal(
                "zoom: missing required batch entry 'symbols'",
                "Provide `batch: [{ target, symbols }]` for the lookup.",
            ),
        );
    }

    if symbol_names.len() == 1 {
        return zoom_one_symbol(
            req,
            ctx,
            &path,
            file,
            &source,
            &symbol_names[0],
            context_lines,
            include_callgraph,
            &mut ZoomAnalysisMemo::default(),
        );
    }

    zoom_batch_symbols(
        req,
        ctx,
        &path,
        file,
        &source,
        &symbol_names,
        context_lines,
        include_callgraph,
    )
}

fn github_zoom_selector(req: &RawRequest) -> Result<String, Response> {
    let value = req
        .params
        .get("symbols")
        .or_else(|| req.params.get("symbol"));
    match value {
        Some(serde_json::Value::String(selector)) if !selector.trim().is_empty() => {
            Ok(selector.trim().to_string())
        }
        Some(serde_json::Value::Array(values)) if !values.is_empty() => values
            .iter()
            .map(|value| value.as_str().filter(|value| !value.trim().is_empty()))
            .collect::<Option<Vec<_>>>()
            .map(|values| values.join(","))
            .ok_or_else(|| {
                Response::error(
                    &req.id,
                    "invalid_request",
                    "zoom: GitHub symbols must be non-empty ordinal strings",
                )
            }),
        _ => Err(Response::error(
            &req.id,
            "invalid_request",
            "zoom: GitHub targets require discussion ordinals in symbols",
        )),
    }
}

/// Raw `symbol` or `symbols` param before language-aware splitting.
fn zoom_symbol_param(params: &serde_json::Value) -> Option<&str> {
    params
        .get("symbol")
        .or_else(|| params.get("symbols"))
        .and_then(|v| v.as_str())
}

fn is_heading_zoom_language(lang: Option<LangId>) -> bool {
    matches!(lang, Some(LangId::Markdown | LangId::Html))
}

const RETRY_UNCHANGED_ZOOM_MESSAGE: &str = "Retrying this exact zoom call will fail again.";
pub(crate) const AMBIGUOUS_SYMBOL_KIND: &str = "ambiguous_symbol";
const MAX_ZOOM_SYMBOL_SUGGESTIONS: usize = 5;

fn deterministic_zoom_refusal(reason: impl AsRef<str>, action: &str) -> String {
    format!(
        "{}. {} {}",
        reason.as_ref().trim_end_matches('.'),
        RETRY_UNCHANGED_ZOOM_MESSAGE,
        action
    )
}

fn outline_symbol_name(symbol: &Symbol, is_heading: bool) -> String {
    if is_heading {
        normalize_heading_label(&symbol.name)
    } else {
        symbol.name.clone()
    }
}

/// Heading suggestions render the DE-LINKED label (`[Label](url)` -> `Label`):
/// zoom accepts plain-text heading queries via normalization, so the URL adds
/// tokens without adding addressability - the long-standing suggestion
/// contract strips it.
fn format_outline_symbol_labeled(symbol: &Symbol, is_heading: bool) -> String {
    format_outline_selector(symbol, &outline_symbol_name(symbol, is_heading))
}

fn format_outline_selector(symbol: &Symbol, name: &str) -> String {
    let start = symbol.range.start_line.saturating_add(1);
    let end = symbol.range.end_line.saturating_add(1).max(start);
    format!("`{name}` (lines {start}-{end})")
}

fn nearest_outline_symbols(
    query: &str,
    all_symbols: &[Symbol],
    is_heading: bool,
    k: usize,
    preferred: Vec<(&Symbol, String)>,
) -> Vec<String> {
    let normalized_query = if is_heading {
        normalize_heading_label(query)
    } else {
        query.to_string()
    };
    if normalized_query.is_empty() {
        return Vec::new();
    }

    let (candidates, names) = if preferred.is_empty() {
        let candidates: Vec<_> = all_symbols
            .iter()
            .filter(|symbol| !is_heading || symbol.kind == SymbolKind::Heading)
            .map(|symbol| (symbol, outline_symbol_name(symbol, is_heading)))
            .filter(|(_, name)| !name.is_empty())
            .collect();
        let available: Vec<_> = candidates.iter().map(|(_, name)| name.clone()).collect();
        let names = suggest_close_symbols(&normalized_query, &available, k);
        (candidates, names)
    } else {
        let names = preferred.iter().map(|(_, name)| name.clone()).collect();
        (preferred, names)
    };
    let mut suggestions = Vec::with_capacity(names.len());

    for name in names {
        for (symbol, candidate_name) in &candidates {
            if candidate_name == &name {
                let rendered = format_outline_selector(symbol, candidate_name);
                if !suggestions.contains(&rendered) {
                    suggestions.push(rendered);
                }
                if suggestions.len() == k {
                    return suggestions;
                }
            }
        }
    }
    suggestions
}

fn closest_outline_symbol<'a>(
    query: &str,
    all_symbols: &'a [Symbol],
    is_heading: bool,
) -> Option<&'a Symbol> {
    let normalized_query = if is_heading {
        normalize_heading_label(query)
    } else {
        query.to_string()
    };
    if normalized_query.is_empty() {
        return None;
    }
    let query_lower = normalized_query.to_lowercase();

    all_symbols
        .iter()
        .filter(|symbol| !is_heading || symbol.kind == SymbolKind::Heading)
        .filter(|symbol| !outline_symbol_name(symbol, is_heading).is_empty())
        .min_by(|left, right| {
            let left_name = outline_symbol_name(left, is_heading).to_lowercase();
            let right_name = outline_symbol_name(right, is_heading).to_lowercase();
            let left_is_substring =
                left_name.contains(&query_lower) || query_lower.contains(&left_name);
            let right_is_substring =
                right_name.contains(&query_lower) || query_lower.contains(&right_name);
            (!left_is_substring)
                .cmp(&(!right_is_substring))
                .then_with(|| {
                    levenshtein_distance(&query_lower, &left_name)
                        .cmp(&levenshtein_distance(&query_lower, &right_name))
                })
                .then_with(|| left_name.cmp(&right_name))
        })
}

fn preferred_declaration_suggestions<'a>(
    query: &str,
    all_symbols: &'a [Symbol],
    lang: Option<LangId>,
    swift_root: Option<tree_sitter::Node<'_>>,
    source: &str,
) -> Vec<(&'a Symbol, String)> {
    let Some(lang @ (LangId::Rust | LangId::TypeScript | LangId::Tsx | LangId::Swift)) = lang
    else {
        return Vec::new();
    };
    let query = split_zoom_line_anchor(query).0;
    let name = declaration_name::strip_prefix(query, Some(lang)).unwrap_or(query);
    let Some(declaration) = declaration_name::parse(name).filter(|d| d.parameters.is_some()) else {
        return Vec::new();
    };
    let base = declaration.member().replace("::", ".");
    let mut candidates: Vec<_> = all_symbols
        .iter()
        .filter_map(|symbol| {
            let qualified = qualified_symbol_name_with_separator(symbol, ".");
            let name =
                outline_owner_alias(symbol, lang).map(|owner| format!("{owner}.{}", symbol.name));
            if lang == LangId::Swift {
                if base != symbol.name
                    && base != qualified
                    && name.as_deref() != Some(base.as_str())
                {
                    return None;
                }
                let node = swift::declaration(swift_root?, source, symbol)?;
                return Some((symbol, swift::format_selector(source, node, &qualified)?));
            }
            let matches_member = base == symbol.name
                || base
                    .strip_suffix(&symbol.name)
                    .is_some_and(|owner| owner.ends_with('.'));
            if matches_member && matches!(symbol.kind, SymbolKind::Function | SymbolKind::Method) {
                Some((symbol, name.unwrap_or(qualified)))
            } else {
                None
            }
        })
        .collect();
    let mut counts = HashMap::new();
    for (_, name) in &candidates {
        *counts.entry(name.clone()).or_insert(0usize) += 1;
    }
    for (symbol, name) in &mut candidates {
        if lang != LangId::Swift || counts[name.as_str()] > 1 {
            *name = format!("{name}#L{}", symbol.range.start_line.saturating_add(1));
        }
    }
    candidates
}

fn symbol_not_found_message(
    symbol_name: &str,
    all_symbols: &[Symbol],
    is_heading: bool,
    preferred: Vec<(&Symbol, String)>,
    definition_hint: impl FnOnce() -> Option<String>,
) -> String {
    let item_label = if is_heading { "heading" } else { "symbol" };
    let suggestions = nearest_outline_symbols(
        symbol_name,
        all_symbols,
        is_heading,
        MAX_ZOOM_SYMBOL_SUGGESTIONS,
        preferred,
    );
    let definition_hint = definition_hint();
    if !suggestions.is_empty() {
        let outline_label = if is_heading {
            "document outline"
        } else {
            "file outline"
        };
        let similar_names = deterministic_zoom_refusal(
            format!("{item_label} '{symbol_name}' not found"),
            &format!(
                "Choose one of these names from the {outline_label}: {}.",
                suggestions.join(", ")
            ),
        );
        return match definition_hint {
            Some(hint) => format!("{hint}\n{similar_names}"),
            None => similar_names,
        };
    }

    if let Some(hint) = definition_hint {
        return hint;
    }

    let symbol_count = all_symbols
        .iter()
        .filter(|symbol| !is_heading || symbol.kind == SymbolKind::Heading)
        .count();
    if let Some(closest) = closest_outline_symbol(symbol_name, all_symbols, is_heading) {
        let container_label = if is_heading { "document" } else { "file" };
        let item_plural = if is_heading { "headings" } else { "symbols" };
        return deterministic_zoom_refusal(
            format!("{item_label} '{symbol_name}' not found"),
            &format!(
                "This {container_label} has {symbol_count} {item_plural}; closest is {}. The requested {item_label} may be in another file, so change `target` or `symbols`.",
                format_outline_symbol_labeled(closest, is_heading)
            ),
        );
    }

    deterministic_zoom_refusal(
        format!("{item_label} '{symbol_name}' not found"),
        if aft_base::tool_gate::reply_tool_available("read") {
            "Read a symbol-less local file or choose a different `target` and `symbols` in the batch."
        } else {
            "Choose a different `target` and `symbols` in the batch."
        },
    )
}

/// Parse a JSON-stringified array of symbol names (`"[\"A\", \"B\"]"`).
///
/// Returns `None` unless the string is a well-formed JSON array whose elements
/// are all strings, so ordinary symbol text (including bracketed code like
/// `[derive]` or heading text starting with `[`) is never misparsed.
fn parse_stringified_symbol_array(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let values: Vec<serde_json::Value> = serde_json::from_str(trimmed).ok()?;
    let mut names = Vec::with_capacity(values.len());
    for value in values {
        let name = value.as_str()?.trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    Some(names)
}

/// Normalize `symbol` / `symbols` into one or more lookup names.
///
/// For code files, a string is split at top-level commas and whitespace. A
/// declaration's prefix and groups within its signature stay intact.
/// A pasted menu entry keeps only its selector before lookup. Markdown/HTML headings
/// keep the full string (headings may contain spaces).
fn parse_zoom_symbol_names(
    params: &serde_json::Value,
    lang: Option<LangId>,
) -> Result<Vec<String>, Response> {
    if let Some(arr) = params.get("symbols").and_then(|v| v.as_array()) {
        let names: Vec<String> = arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter_map(|name| {
                if is_heading_zoom_language(lang) {
                    let name = name.trim();
                    (!name.is_empty()).then(|| name.to_string())
                } else {
                    normalize_zoom_symbol_entry(name)
                }
            })
            .collect();
        return Ok(names);
    }

    let Some(raw) = zoom_symbol_param(params) else {
        return Ok(Vec::new());
    };

    // Some models JSON-stringify the array form ("[\"A\", \"B\"]"). Absorb it
    // instead of treating the serialized text as one symbol name; without this
    // the lookup fails with a not-found whose suggestions are the very names
    // the caller sent.
    if let Some(names) = parse_stringified_symbol_array(raw) {
        return Ok(if is_heading_zoom_language(lang) {
            names
        } else {
            names
                .iter()
                .filter_map(|name| normalize_zoom_symbol_entry(name))
                .collect()
        });
    }

    if is_heading_zoom_language(lang) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![trimmed.to_string()]);
    }

    Ok(split_zoom_symbol_list(raw, lang))
}

fn split_zoom_symbol_list(raw: &str, lang: Option<LangId>) -> Vec<String> {
    let Some(raw) = normalize_zoom_symbol_entry(raw) else {
        return Vec::new();
    };
    declaration_name::split_symbol_string(&raw, lang)
        .iter()
        .filter_map(|name| normalize_zoom_symbol_entry(name))
        .collect()
}

fn normalize_zoom_symbol_entry(raw: &str) -> Option<String> {
    let entry = raw
        .split_once(" — ")
        .map_or(raw, |(selector, _)| selector)
        .trim();
    let entry = entry.strip_prefix("- ").unwrap_or(entry).trim();
    let entry = entry
        .strip_prefix('`')
        .and_then(|entry| entry.strip_suffix('`'))
        .unwrap_or(entry)
        .trim();
    (!entry.is_empty()).then(|| entry.to_string())
}

fn zoom_batch_symbols(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    file: &str,
    source: &ZoomSource<'_>,
    symbol_names: &[String],
    context_lines: usize,
    include_callgraph: bool,
) -> Response {
    let mut entries = Vec::with_capacity(symbol_names.len());
    let mut all_ok = true;
    let mut analysis = ZoomAnalysisMemo::default();

    for name in symbol_names {
        capture::leaf(entries.len());
        analysis.batch_entry = Some(entries.len());
        let resp = zoom_one_symbol(
            req,
            ctx,
            path,
            file,
            source,
            name,
            context_lines,
            include_callgraph,
            &mut analysis,
        );
        crate::tool_progress::report();
        let json = match serde_json::to_value(&resp) {
            Ok(v) => v,
            Err(err) => {
                return Response::error(
                    &req.id,
                    "internal_error",
                    format!("zoom: failed to serialize batch entry: {err}"),
                );
            }
        };
        if !resp.success || resp.data["kind"] == AMBIGUOUS_SYMBOL_KIND {
            all_ok = false;
        }
        entries.push(serde_json::json!({
            "name": name,
            "response": json,
        }));
    }

    append_batch_url_heading_lists(ctx, &analysis, &mut entries);
    Response::success(
        &req.id,
        serde_json::json!({
            "complete": all_ok,
            "symbols": entries,
        }),
    )
}

fn zoom_one_symbol(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    file: &str,
    source: &ZoomSource<'_>,
    symbol_name: &str,
    context_lines: usize,
    include_callgraph: bool,
    analysis: &mut ZoomAnalysisMemo,
) -> Response {
    let mut content_files = BTreeSet::from([path.to_path_buf()]);
    let mut response = if is_http_url(file) && detect_language(path) == Some(LangId::Json) {
        // The keys can be selected in a body that was cut off, so they are
        // looked up in the text and not in a parsed document.
        analysis
            .url_json_keys
            .entry(file.to_string())
            .or_insert_with(|| super::url_output::JsonKeys::scan(&source.text))
            .preview(req, &source.text, Some(symbol_name))
    } else {
        zoom_one_symbol_inner(
            req,
            ctx,
            path,
            file,
            source,
            symbol_name,
            context_lines,
            include_callgraph,
            analysis,
            &mut content_files,
        )
    };
    if is_http_url(file) {
        if !response.success
            && response.data["code"] == "symbol_not_found"
            && is_heading_zoom_language(detect_language(path))
        {
            let message = format!(
                "Heading {symbol_name:?} not found. URL zoom looks up HTML/Markdown headings."
            );
            if let Some(index) = analysis.batch_entry {
                analysis
                    .last_url_heading_misses
                    .insert(file.to_string(), (path.to_path_buf(), index));
                response.data["message"] = message.into();
            } else if let Ok(symbols) = ctx.provider().list_symbols(path) {
                response.data["message"] = append_url_heading_list(message, &symbols).into();
            }
        }
        super::url_output::disclose_download(path, &mut response);
        content_files.clear();
    }
    response.data["content_files"] = serde_json::json!(content_files);
    response
}

fn append_batch_url_heading_lists(
    ctx: &AppContext,
    analysis: &ZoomAnalysisMemo,
    entries: &mut [serde_json::Value],
) {
    // Both batch shapes render messages in request order. Attach each URL's
    // list to its last miss so the earlier misses stay short in every host.
    for (path, index) in analysis.last_url_heading_misses.values() {
        let message = &mut entries[*index]["response"]["message"];
        if let (Some(text), Ok(symbols)) = (message.as_str(), ctx.provider().list_symbols(path)) {
            *message = append_url_heading_list(text.to_string(), &symbols).into();
        }
    }
}

fn append_url_heading_list(mut message: String, symbols: &[Symbol]) -> String {
    if symbols.is_empty() {
        message.push_str(" No headings available. Use a Markdown or HTML URL with headings.");
        return message;
    }

    let mut counts = HashMap::new();
    let names: Vec<_> = symbols
        .iter()
        .map(|symbol| visible_heading_label(&symbol.name))
        .collect();
    for (symbol, name) in symbols.iter().zip(&names) {
        *counts.entry(name.clone()).or_insert(0usize) += 1;
        if !symbol.scope_chain.is_empty() {
            // A literal heading can also collide with another heading's qualified name.
            *counts
                .entry(visible_heading_label(&qualified_heading_name(symbol)))
                .or_insert(0) += 1;
        }
    }
    message.push_str(" Use the same URL with one of these values for `symbols`:\n");
    for (symbol, name) in symbols.iter().zip(names) {
        let start = symbol.range.start_line + 1;
        let end = symbol.range.end_line + 1;
        let selector = if counts[name.as_str()] > 1 {
            format!("{name}#L{start}")
        } else {
            name
        };
        message.push_str(&format!("- {selector} (lines {start}-{end})\n"));
    }
    message
}

#[allow(clippy::too_many_arguments)]
fn zoom_one_symbol_inner(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    file: &str,
    source: &ZoomSource<'_>,
    symbol_name: &str,
    context_lines: usize,
    include_callgraph: bool,
    analysis: &mut ZoomAnalysisMemo,
    content_files: &mut BTreeSet<PathBuf>,
) -> Response {
    let shown = source;
    let source: &str = &shown.text;
    // Keep raw heading labels for outline display. Zoom resolves heading names in tiers:
    // exact raw text, normalized text, case-insensitive normalized text, then anchor slugs.
    // Code lookups start with the provider's symbol names.
    let lang = detect_language(path);
    let is_heading = is_heading_zoom_language(lang);

    // JSON files resolve dotted paths (`a.b.c`, `servers[0]`) against the parsed
    // document in addition to literal top-level keys. See `resolve_json_zoom`.
    if lang == Some(LangId::Json) {
        let parsed = analysis
            .json
            .entry(file.to_string())
            .or_insert_with(|| zoom_parse_source(path, source));
        return resolve_json_zoom(
            req,
            ctx,
            path,
            shown,
            symbol_name,
            context_lines,
            include_callgraph,
            parsed,
        );
    }

    if let Err(error) = crate::data_layer::grammar::prepare_for_read(ctx, path) {
        return crate::data_layer::grammar::error_response_for_path(&req.id, &error, path);
    }
    let matches = match resolve_zoom_symbol(
        ctx.provider(),
        path,
        symbol_name,
        lang,
        source,
        file,
        analysis,
    ) {
        Ok(matches) => matches,
        Err(e) => return crate::data_layer::grammar::error_response_for_path(&req.id, &e, path),
    };

    // LSP-enhanced disambiguation (S03)
    let mut matches = if let Some(hints) = lsp_hints::parse_lsp_hints(req) {
        lsp_hints::apply_lsp_disambiguation(
            matches,
            &hints,
            &ctx.resolve_relative_path(Path::new(".")),
        )
    } else {
        matches
    };

    if let Some(deny) = aft_base::read_deny::current().filter(|deny| deny.rule_filter().is_some()) {
        matches.retain(|candidate| {
            Path::new(&candidate.file) == path
                || !deny.leaves_out_target(Path::new(&candidate.file))
        });
    }

    content_files.extend(
        matches
            .iter()
            .map(|candidate| PathBuf::from(&candidate.file)),
    );
    if matches.len() > 1 {
        let separator = match crate::data_layer::grammar::downloaded_language(path) {
            Some("systemverilog") => "::",
            _ => ".",
        };
        let names = ambiguous_symbol_selectors(&matches, lang, symbol_name, separator);
        let mut suggestions = Vec::with_capacity(names.len());
        for (candidate, name) in matches.iter().zip(names) {
            let mut selector = name;
            let selectable = loop {
                let resolved = match resolve_zoom_symbol(
                    ctx.provider(),
                    path,
                    &selector,
                    lang,
                    source,
                    file,
                    analysis,
                ) {
                    Ok(resolved) => resolved,
                    Err(e) => {
                        return crate::data_layer::grammar::error_response_for_path(
                            &req.id, &e, path,
                        )
                    }
                };
                if resolved.len() == 1
                    && resolved[0].file == candidate.file
                    && resolved[0].symbol.range == candidate.symbol.range
                {
                    break true;
                }
                if split_zoom_line_anchor(&selector).1.is_some() {
                    break false;
                }
                selector = format!(
                    "{selector}#L{}",
                    candidate.symbol.range.start_line.saturating_add(1)
                );
            };
            suggestions.push(selectable.then_some(selector));
        }
        let content = render_ambiguous_symbol_menu(symbol_name, &matches, &suggestions);
        let candidates = matches
            .iter()
            .zip(suggestions.iter())
            .map(|(candidate, selector)| {
                let sym = &candidate.symbol;
                let mut value = serde_json::json!({
                    "name": sym.name.clone(),
                    "kind": symbol_kind_string(&sym.kind),
                    "range": sym.range.clone(),
                    "signature": sym.signature.clone(),
                });
                if let Some(selector) = selector {
                    value["qualified_name"] = serde_json::json!(selector);
                }
                value
            })
            .collect::<Vec<_>>();

        return Response::success(
            &req.id,
            serde_json::json!({
                "name": symbol_name,
                "kind": AMBIGUOUS_SYMBOL_KIND,
                "content": content,
                "context_before": [],
                "context_after": [],
                "annotations": empty_annotations(),
                "candidates": candidates,
            }),
        );
    }

    if matches.is_empty() {
        let msg = match crate::parser::list_symbols_shared(
            ctx.provider(),
            path,
            cfg!(feature = "wasm-grammars"),
        ) {
            Ok(all_symbols) => {
                let swift_root = analysis
                    .swift_trees
                    .get(file)
                    .map(tree_sitter::Tree::root_node);
                let preferred = preferred_declaration_suggestions(
                    symbol_name,
                    &all_symbols,
                    lang,
                    swift_root,
                    source,
                );
                symbol_not_found_message(symbol_name, &all_symbols, is_heading, preferred, || {
                    // This index describes the working checkout, not a URL or Git revision.
                    if is_heading
                        || is_http_url(file)
                        || crate::revision_read::requested_ref(req).is_some()
                    {
                        return None;
                    }
                    definition_hint::for_miss(req, ctx, path, symbol_name, content_files)
                })
            }
            Err(error) if crate::data_layer::grammar::is_grammar_error(&error) => {
                return crate::data_layer::grammar::error_response_for_path(&req.id, &error, path)
            }
            Err(_) => deterministic_zoom_refusal(
                format!("symbol '{symbol_name}' not found"),
                "List the file outline, then change `target` or `symbols`.",
            ),
        };
        return Response::error(&req.id, "symbol_not_found", msg);
    }

    let target = &matches[0].symbol;
    let start = target.range.start_line as usize;
    let end = target.range.end_line as usize;

    // When re-export following resolved to a different file, show that file's lines.
    let resolved_file_path = std::path::Path::new(&matches[0].file);
    capture::followed_path(path, resolved_file_path);
    let followed = if resolved_file_path != path {
        analysis.followed_source(resolved_file_path)
    } else {
        None
    };
    let effective = followed.as_deref().unwrap_or(shown);

    let resolved_lang =
        crate::parser::detect_language_any(resolved_file_path, cfg!(feature = "wasm-grammars"));
    let container_outline = if might_have_container_members(target) {
        match build_container_outline(ctx, resolved_file_path, target) {
            Ok(outline) => Some(outline),
            Err(e) => {
                return crate::data_layer::grammar::error_response_for_path(
                    &req.id,
                    &e,
                    resolved_file_path,
                );
            }
        }
    } else {
        None
    };

    if should_return_member_menu(target, resolved_lang, container_outline.as_ref()) {
        let kind_str = symbol_kind_string(&target.kind);
        let zoom_enabled = ctx.tool_enabled("aft_zoom");
        let menu = format!(
            "{}. {}{}",
            render_container_member_menu(
                target,
                container_outline.as_ref().unwrap(),
                zoom_enabled,
                resolved_lang
            ),
            RETRY_UNCHANGED_ZOOM_MESSAGE,
            member_body_hint(zoom_enabled),
        );
        let resp = ZoomResponse {
            name: target.name.clone(),
            kind: kind_str,
            range: target.range.clone(),
            content: menu,
            context_before: Vec::new(),
            context_after: Vec::new(),
            annotations: Annotations {
                calls_out: Vec::new(),
                called_by: Vec::new(),
                other_calls: 0,
            },
        };
        return match serde_json::to_value(&resp) {
            Ok(resp_json) => Response::success(&req.id, resp_json),
            Err(err) => Response::error(
                &req.id,
                "internal_error",
                format!("zoom: failed to serialize response: {err}"),
            ),
        };
    }

    // Only join the body when the response actually displays it.
    let content = effective.body(start, end);
    #[cfg(test)]
    ZOOM_BODY_JOIN_BYTES.with(|bytes| bytes.set(bytes.get() + content.len()));
    let context_before = effective.lines_before(start, context_lines);
    let context_after = effective.lines_after(end, context_lines);

    // The call annotations below come from this file's own syntax tree and
    // are always computed. When the callgraph index is not ready, zoom adds an
    // explicit `callgraph` field with its status so the reader knows no
    // index-backed (cross-file) information is included.
    let callgraph_unavailable = if include_callgraph {
        unavailable_callgraph_field(ctx)
    } else {
        None
    };
    let (calls_out, called_by, other_calls) = if include_callgraph {
        let enrichments = &mut analysis.enrichments;
        if !enrichments.contains_key(resolved_file_path) {
            #[cfg(test)]
            ZOOM_ENRICHMENT_BUILDS.with(|count| count.set(count.get() + 1));
            let symbols = match crate::parser::list_symbols_shared(
                ctx.provider(),
                resolved_file_path,
                cfg!(feature = "wasm-grammars"),
            ) {
                Ok(symbols) => symbols,
                Err(e) => {
                    return crate::data_layer::grammar::error_response_for_path(
                        &req.id,
                        &e,
                        resolved_file_path,
                    )
                }
            };
            let resolved_source = effective.text.to_string();
            let (tree, lang) = match zoom_parse_source(resolved_file_path, &resolved_source) {
                Ok(parsed) => parsed,
                Err(e) => {
                    return crate::data_layer::grammar::error_response_for_path(
                        &req.id,
                        &e,
                        resolved_file_path,
                    )
                }
            };
            let calls = extract_calls_with_ranges(&resolved_source, tree.root_node(), lang);
            let calls_by_name = index_calls_by_name(&calls);
            let line_starts = zoom_line_starts(&resolved_source);
            let local_names = symbols.iter().map(|symbol| symbol.name.clone()).collect();
            let imported_bindings = imported_call_bindings(&resolved_source, &tree, lang);
            enrichments.insert(
                resolved_file_path.to_path_buf(),
                ZoomEnrichment {
                    symbols,
                    local_names,
                    imported_bindings,
                    source: resolved_source,
                    tree,
                    calls,
                    calls_by_name,
                    line_starts,
                },
            );
        }
        let enrichment = &enrichments[resolved_file_path];
        let resolved_source = &enrichment.source;
        let line_starts = &enrichment.line_starts;
        let all_file_calls = &enrichment.calls;
        let signature_byte_start = zoom_line_col_to_byte(
            resolved_source,
            line_starts,
            target.range.start_line,
            target.range.start_col,
        );
        let signature_byte_end = zoom_line_col_to_byte(
            resolved_source,
            line_starts,
            target.range.end_line,
            target.range.end_col,
        );
        let (target_byte_start, target_byte_end) = symbol_body_byte_range(
            enrichment.tree.root_node(),
            signature_byte_start,
            signature_byte_end,
        )
        .unwrap_or((signature_byte_start, signature_byte_end));

        let raw_calls = all_file_calls.iter().filter(|call| {
            call.start_byte >= target_byte_start && call.end_byte <= target_byte_end
        });
        let mut calls_out = Vec::new();
        let mut other_calls = 0u32;
        for call in raw_calls {
            // Preserve local declarations (including recursion) and imported
            // bindings. Summarize unbound calls instead of listing builtins and
            // ordinary receiver methods that cannot be followed to a symbol.
            if is_followable_call(call, enrichment) {
                calls_out.push(CallRef {
                    name: call.name.clone(),
                    line: call.line,
                    extra_count: 0,
                });
            } else {
                other_calls = other_calls.saturating_add(1);
            }
        }
        let calls_out = dedupe_call_refs_by_name(calls_out);

        let called_by = zoom_called_by(enrichment, target);

        (calls_out, called_by, other_calls)
    } else {
        (Vec::new(), Vec::new(), 0)
    };

    let kind_str = symbol_kind_string(&target.kind);

    let resp = ZoomResponse {
        name: target.name.clone(),
        kind: kind_str,
        range: target.range.clone(),
        content,
        context_before,
        context_after,
        annotations: Annotations {
            calls_out,
            called_by,
            other_calls,
        },
    };

    match serde_json::to_value(&resp) {
        Ok(mut resp_json) => {
            if let Some(unavailable) = callgraph_unavailable {
                resp_json["callgraph"] = unavailable;
            }
            Response::success(&req.id, resp_json)
        }
        Err(err) => Response::error(
            &req.id,
            "internal_error",
            format!("zoom: failed to serialize response: {err}"),
        ),
    }
}

fn zoom_called_by(enrichment: &ZoomEnrichment, target: &Symbol) -> Vec<CallRef> {
    let Some(matching_calls) = enrichment.calls_by_name.get(&target.name) else {
        return Vec::new();
    };
    let byte =
        |line, col| zoom_line_col_to_byte(&enrichment.source, &enrichment.line_starts, line, col);
    let call_of = |index: &usize| &enrichment.calls[*index];
    let mut called_by = Vec::new();
    for sym in enrichment.symbols.iter() {
        if sym.name == target.name && sym.range.start_line == target.range.start_line {
            continue; // skip self
        }
        let start = byte(sym.range.start_line, sym.range.start_col);
        let end = byte(sym.range.end_line, sym.range.end_col);
        let first = matching_calls.partition_point(|index| {
            #[cfg(test)]
            ZOOM_CALL_NAME_COMPARISONS.with(|count| count.set(count.get() + 1));
            call_of(index).start_byte < start
        });
        // Each enclosing symbol can own a nested call. Keep symbol order and
        // visit only that symbol's byte window, in the original call order.
        for call in matching_calls[first..].iter().map(call_of) {
            #[cfg(test)]
            ZOOM_CALL_NAME_COMPARISONS.with(|count| count.set(count.get() + 1));
            if call.start_byte > end {
                break;
            }
            if call.end_byte <= end {
                called_by.push(CallRef {
                    name: sym.name.clone(),
                    line: call.line,
                    extra_count: 0,
                });
            }
        }
    }
    dedupe_call_refs_by_name(called_by)
}

/// The `callgraph` field of a `callgraph:true` zoom when the callgraph index
/// is not ready: the analysis code plus the index status and cause. None when
/// the index is ready. Zoom's own call lists are file-local and unaffected.
/// Reading a legacy index's status never starts a build. For a linked
/// worktree served by a view, whose graph is built on first use, this zoom
/// counts as that first use and can start the build.
fn unavailable_callgraph_field(ctx: &AppContext) -> Option<serde_json::Value> {
    use crate::feature_status::{observe_callgraph_query, IndexEffective};
    // With the data layer on, its call graph is the one the call-graph
    // commands answer from, so its readiness decides the field.
    if let Some(field) = crate::data_layer::surfaces::zoom_callgraph_field(ctx) {
        return field;
    }
    // Timing hooks for the read-bound test. Unconfigured test contexts have no
    // cache root, so the hooks are skipped there instead of panicking.
    let observation = observe_callgraph_query(ctx, ctx);
    let code = match observation.effective {
        IndexEffective::Ready => return None,
        IndexEffective::Off => "callgraph_off",
        IndexEffective::Building => "callgraph_building",
        IndexEffective::Unavailable => "callgraph_unavailable",
    };
    Some(serde_json::json!({
        "status": "unavailable",
        "code": code,
        "index": observation.consumer_json(),
    }))
}

fn empty_annotations() -> serde_json::Value {
    serde_json::json!({
        "calls_out": [],
        "called_by": [],
    })
}

fn member_body_hint(zoom_enabled: bool) -> &'static str {
    if zoom_enabled {
        " Pick one of the listed member names and zoom it for its body."
    } else {
        aft_base::tool_gate::reply_hint(
            "read",
            " Pick one of the listed member names and read it for its body.",
        )
    }
}

#[test]
fn reply_availability_omits_member_followup_when_neither_tool_is_offered() {
    use aft_base::tool_gate::ReplyToolAvailability;
    assert_eq!(
        member_body_hint(true),
        " Pick one of the listed member names and zoom it for its body."
    );
    assert_eq!(
        member_body_hint(false),
        " Pick one of the listed member names and read it for its body."
    );
    let _scope = ReplyToolAvailability::configured(vec!["read".into(), "aft_zoom".into()]).enter();
    assert_eq!(member_body_hint(false), "");
}

fn render_ambiguous_symbol_menu(
    symbol_name: &str,
    matches: &[SymbolMatch],
    suggestions: &[Option<String>],
) -> String {
    let mut lines = vec![format!(
        "symbol '{symbol_name}' is ambiguous ({} candidates) and cannot choose a body. {}",
        suggestions.len(),
        RETRY_UNCHANGED_ZOOM_MESSAGE,
    )];
    if suggestions.iter().any(Option::is_some) {
        lines[0].push_str(
            " Pick one of these qualified names and pass the backticked name as `symbols`:",
        );
    }

    for (candidate, selector) in matches.iter().zip(suggestions) {
        let signature = candidate
            .symbol
            .signature
            .as_deref()
            .filter(|signature| !signature.trim().is_empty())
            .unwrap_or(&candidate.symbol.name);
        let start_line = candidate.symbol.range.start_line.saturating_add(1);
        let end_line = candidate.symbol.range.end_line.saturating_add(1);
        if let Some(selector) = selector {
            lines.push(format!(
                "- `{selector}` — {signature} (lines {start_line}-{end_line})"
            ));
        } else {
            lines.push(format!("- {signature} (lines {start_line}-{end_line})"));
        }
    }

    lines.join("\n")
}

fn ambiguous_symbol_selectors(
    matches: &[SymbolMatch],
    lang: Option<LangId>,
    query: &str,
    separator: &str,
) -> Vec<String> {
    let qualified_names = matches
        .iter()
        .map(|candidate| ambiguity_qualified_name(&candidate.symbol, lang, separator))
        .collect::<Vec<_>>();
    // Dropping a Swift argument filter or resolving an outline owner alias can
    // admit additional declarations on retry, even if the name is unique here.
    let needs_anchor = (lang == Some(LangId::Swift) && query.contains('('))
        || lang.is_some_and(|lang| {
            matches
                .iter()
                .any(|m| outline_owner_alias(&m.symbol, lang).is_some())
        });
    let mut counts = HashMap::new();
    for name in &qualified_names {
        *counts.entry(name.clone()).or_insert(0usize) += 1;
    }

    matches
        .iter()
        .zip(qualified_names)
        .map(|(candidate, name)| {
            if needs_anchor || counts[name.as_str()] > 1 {
                format!(
                    "{name}#L{}",
                    candidate.symbol.range.start_line.saturating_add(1)
                )
            } else {
                name
            }
        })
        .collect()
}

fn ambiguity_qualified_name(symbol: &Symbol, lang: Option<LangId>, separator: &str) -> String {
    if lang == Some(LangId::Rust) {
        if let Some(parent) = rust_outline_impl_parent(symbol) {
            return format!("{parent}.{}", symbol.name);
        }
    }
    qualified_symbol_name_with_separator(symbol, separator)
}

#[cfg(test)]
thread_local! {
    static DISTANCE_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod unicode_tests {
    use super::*;

    #[test]
    fn unicode_distance_uses_linear_workspace() {
        let source = "é".repeat(128);
        let target = format!("{}x", "é".repeat(127));
        assert_eq!(levenshtein_distance(&source, &target), 1);
        assert_eq!(DISTANCE_CELLS.with(|count| count.get()), 2 * (128 + 1));
        assert_eq!(levenshtein_distance("é", "e"), 1);
        assert_eq!(levenshtein_distance("", "猫"), 1);
    }
}

pub(crate) fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    let s1_chars: Vec<char> = s1.chars().collect();
    let s2_chars: Vec<char> = s2.chars().collect();
    let len1 = s1_chars.len();
    let len2 = s2_chars.len();

    let mut previous: Vec<usize> = (0..=len2).collect();
    let mut current = vec![0; len2 + 1];
    #[cfg(test)]
    DISTANCE_CELLS.with(|count| count.set(previous.len() + current.len()));

    for i in 1..=len1 {
        current[0] = i;
        for j in 1..=len2 {
            if s1_chars[i - 1] == s2_chars[j - 1] {
                current[j] = previous[j - 1];
            } else {
                current[j] = 1 + previous[j].min(current[j - 1]).min(previous[j - 1]);
            }
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous[len2]
}

pub(super) fn suggest_close_symbols(query: &str, available: &[String], k: usize) -> Vec<String> {
    let mut unique: Vec<&String> = available.iter().collect();
    unique.sort();
    unique.dedup();

    let query_lower = query.to_lowercase();
    let query_len = query_lower.chars().count();
    let max_dist = std::cmp::max(2, query_len / 3);

    let mut scored: Vec<(bool, usize, &String)> = unique
        .into_iter()
        .map(|name| {
            let name_lower = name.to_lowercase();
            let is_substring =
                name_lower.contains(&query_lower) || query_lower.contains(&name_lower);
            let is_wildcard = if let (Some(first_idx), Some(last_idx)) =
                (query_lower.find('_'), query_lower.rfind('_'))
            {
                let prefix = &query_lower[..=first_idx];
                let suffix = &query_lower[last_idx..];
                name_lower.starts_with(prefix) && name_lower.ends_with(suffix)
            } else {
                false
            };
            let is_match = is_substring || is_wildcard;
            let dist = levenshtein_distance(&query_lower, &name_lower);
            (is_match, dist, name)
        })
        .filter(|&(is_match, dist, _)| is_match || dist <= max_dist)
        .collect();

    scored.sort_by(|a, b| {
        let a_match = a.0;
        let b_match = b.0;
        (!a_match)
            .cmp(&(!b_match))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    scored
        .into_iter()
        .take(k)
        .map(|(_, _, name)| name.clone())
        .collect()
}

fn resolve_zoom_symbol(
    provider: &dyn LanguageProvider,
    path: &Path,
    query: &str,
    lang: Option<LangId>,
    source: &str,
    file: &str,
    analysis: &mut ZoomAnalysisMemo,
) -> Result<Vec<SymbolMatch>, crate::error::AftError> {
    let (name, anchor_line) = split_zoom_line_anchor(query);
    if is_heading_zoom_language(lang) {
        return resolve_heading_symbols(provider, path, name, anchor_line);
    }

    let downloaded = crate::data_layer::grammar::downloaded_language(path);
    // Swift argument labels can identify a method even when a same-line
    // top-level function is an exact match for the unqualified base name.
    let defer_exact = lang == Some(LangId::Swift) && name.contains('(');
    let lookup_exact = |name: &str| {
        let matches = resolve_code_zoom_name(provider, path, name, lang, downloaded, anchor_line)?;
        Ok::<_, crate::error::AftError>(if defer_exact {
            matches
        } else {
            prefer_exact_qualified_name(matches, name, lang, anchor_line)
        })
    };
    let lookup = |name: &str| {
        let mut matches = lookup_exact(name)?;
        // Only the owner path takes part; generic and parameter text keep
        // their separators.
        let owner_name = name.find(['(', '<']).map_or(name, |end| &name[..end]);
        // The built-in provider matches all-dot or all-`::` names. Retry
        // mixed separators (and downloaded grammars) with dotted owners.
        if matches.is_empty()
            && owner_name.contains("::")
            && (downloaded.is_some() || owner_name.contains('.'))
        {
            let dotted = format!(
                "{}{}",
                owner_name.replace("::", "."),
                &name[owner_name.len()..]
            );
            matches = lookup_exact(&dotted)?;
        }
        Ok::<_, crate::error::AftError>(matches)
    };

    let mut matches = lookup(name)?;
    if !matches.is_empty() {
        return Ok(matches);
    }
    let name = if let Some(signature) = declaration_name::strip_prefix(name, lang) {
        matches = lookup(signature)?;
        if !matches.is_empty() {
            return Ok(matches);
        }
        signature
    } else {
        name
    };
    // Every retry keeps the requested member: the last segment before the
    // parameter list. A name that cannot be split that way gets no retry,
    // because a cut in the wrong place could look up the member's owner.
    let Some(declared) = declaration_name::parse(name) else {
        return Ok(matches);
    };
    let without_generics = declared.without_generics();
    if without_generics != name {
        matches = lookup(&without_generics)?;
        if !matches.is_empty() {
            return Ok(matches);
        }
    }

    let base = declared.member();
    let swift_arguments = declared
        .parameters
        .filter(|_| lang == Some(LangId::Swift))
        .map(|parameters| &parameters[1..]);
    if let Some(text) = swift_arguments {
        matches = lookup(base)?;
        if matches.is_empty() {
            return Ok(matches);
        }
        // Pasted text can distinguish overloads that have the same labels.
        // Only discard that detail if no declaration matches the literal prefix.
        if let Some(prefix) = swift::signature_prefix(text) {
            let root = swift_zoom_tree(analysis, file, path, source)?.root_node();
            let literal: Vec<_> = matches
                .iter()
                .filter(|candidate| {
                    swift::declaration(root, source, &candidate.symbol)
                        .is_some_and(|node| swift::matches_signature_prefix(source, node, prefix))
                })
                .cloned()
                .collect();
            if !literal.is_empty() {
                return Ok(prefer_exact_qualified_name(
                    literal,
                    base,
                    lang,
                    anchor_line,
                ));
            }
        }
        if let Some(arguments) = swift::parse_selector(base, text) {
            if arguments.is_empty_prefix() {
                return Ok(prefer_exact_qualified_name(
                    matches,
                    base,
                    lang,
                    anchor_line,
                ));
            }
            let root = swift_zoom_tree(analysis, file, path, source)?.root_node();
            let declarations = matches.iter().filter_map(|candidate| {
                swift::declaration(root, source, &candidate.symbol).map(|node| (candidate, node))
            });
            let selected: Vec<_> = declarations
                .clone()
                .filter(|(_, node)| arguments.matches(source, *node))
                .map(|(candidate, _)| candidate.clone())
                .collect();
            if !selected.is_empty() {
                return Ok(prefer_exact_qualified_name(
                    selected,
                    base,
                    lang,
                    anchor_line,
                ));
            }
            if arguments.allows_base_fallback() {
                return Ok(prefer_exact_qualified_name(
                    matches,
                    base,
                    lang,
                    anchor_line,
                ));
            }
            // A wrong label can still identify one in-file declaration by its
            // name. Don't choose between overloads or return a same-named property.
            if anchor_line.is_none() {
                let mut in_file =
                    declarations.filter(|(candidate, _)| Path::new(&candidate.file) == path);
                if let (Some((only, _)), None) = (in_file.next(), in_file.next()) {
                    return Ok(vec![only.clone()]);
                }
            }
            return Ok(selected);
        }
        return Ok(prefer_exact_qualified_name(
            matches,
            base,
            lang,
            anchor_line,
        ));
    }

    if base == name || base == without_generics {
        return Ok(matches);
    }
    lookup(base)
}

fn resolve_code_zoom_name(
    provider: &dyn LanguageProvider,
    path: &Path,
    name: &str,
    lang: Option<LangId>,
    downloaded: Option<&str>,
    anchor_line: Option<u32>,
) -> Result<Vec<SymbolMatch>, crate::error::AftError> {
    let mut matches = if let Some(language) = downloaded {
        crate::parser::list_symbols_shared(provider, path, true)?
            .iter()
            .filter(|symbol| {
                symbol.name == name
                    || (language == "systemverilog"
                        && symbol.scope_chain.iter().try_fold(name, |rest, scope| {
                            rest.strip_prefix(scope.as_str())?.strip_prefix("::")
                        }) == Some(symbol.name.as_str()))
                    || symbol.parent.as_ref().is_some_and(|parent| {
                        format!("{parent}.{}", symbol.name) == name
                            || format!("{parent}:{}", symbol.name) == name
                    })
            })
            .cloned()
            .map(|symbol| SymbolMatch {
                file: path.display().to_string(),
                symbol,
            })
            .collect()
    } else {
        match provider.resolve_symbol(path, name) {
            Err(crate::error::AftError::SymbolNotFound { .. }) => Vec::new(),
            result => result?,
        }
    };
    if let Some(lang @ (LangId::Rust | LangId::Swift)) = lang {
        add_outline_owner_matches(provider, path, name, lang, &mut matches)?;
    }
    retain_zoom_line(&mut matches, anchor_line);
    Ok(matches)
}

fn prefer_exact_qualified_name(
    mut matches: Vec<SymbolMatch>,
    name: &str,
    lang: Option<LangId>,
    anchor_line: Option<u32>,
) -> Vec<SymbolMatch> {
    if anchor_line.is_some() && matches.len() > 1 {
        let mut exact = matches.iter().enumerate().filter(|(_, candidate)| {
            ambiguity_qualified_name(&candidate.symbol, lang, ".") == name
                || ambiguity_qualified_name(&candidate.symbol, lang, "::") == name
        });
        if let (Some((index, _)), None) = (exact.next(), exact.next()) {
            return vec![matches.swap_remove(index)];
        }
    }
    matches
}

fn retain_zoom_line(matches: &mut Vec<SymbolMatch>, anchor_line: Option<u32>) {
    if let Some(line) = anchor_line {
        matches.retain(|candidate| candidate.symbol.range.start_line.saturating_add(1) == line);
    }
}

fn swift_zoom_tree<'a>(
    analysis: &'a mut ZoomAnalysisMemo,
    file: &str,
    path: &Path,
    source: &str,
) -> Result<&'a tree_sitter::Tree, crate::error::AftError> {
    use std::collections::hash_map::Entry;
    Ok(match analysis.swift_trees.entry(file.to_string()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(zoom_parse_source(path, source)?.0),
    })
}

fn rust_outline_impl_parent(symbol: &Symbol) -> Option<&str> {
    // The Rust parser stores the full impl target in scope_chain but outlines
    // use its base type (parent). Ordinary module paths have no such alias.
    match (symbol.scope_chain.as_slice(), symbol.parent.as_deref()) {
        ([scope], Some(parent)) if scope != parent => Some(parent),
        _ => None,
    }
}

fn add_outline_owner_matches(
    provider: &dyn LanguageProvider,
    path: &Path,
    name: &str,
    lang: LangId,
    matches: &mut Vec<SymbolMatch>,
) -> Result<(), crate::error::AftError> {
    let Some((parent, member)) = name.rsplit_once('.').or_else(|| name.rsplit_once("::")) else {
        return Ok(());
    };
    let symbols =
        crate::parser::list_symbols_shared(provider, path, cfg!(feature = "wasm-grammars"))?;
    matches.extend(
        symbols
            .iter()
            .filter(|symbol| {
                symbol.name == member && outline_owner_alias(symbol, lang) == Some(parent)
            })
            .cloned()
            .map(|symbol| SymbolMatch {
                file: path.display().to_string(),
                symbol,
            }),
    );
    Ok(())
}

fn outline_owner_alias(symbol: &Symbol, lang: LangId) -> Option<&str> {
    match lang {
        LangId::Rust => rust_outline_impl_parent(symbol),
        // A nested Swift type can be visible under its short name in the
        // outline even though the provider expects the entire scope chain.
        LangId::Swift if symbol.scope_chain.len() > 1 => symbol.parent.as_deref(),
        _ => None,
    }
}

/// Parse the 1-based `#L<n>` suffix used to distinguish equal qualified names.
fn split_zoom_line_anchor(query: &str) -> (&str, Option<u32>) {
    let Some((name, line)) = query.rsplit_once("#L") else {
        return (query, None);
    };
    let Ok(line) = line.parse::<u32>() else {
        return (query, None);
    };
    if name.is_empty() || line == 0 {
        return (query, None);
    }
    (name, Some(line))
}

/// A resolved JSON node: the tree-sitter node plus the human-readable path
/// segments used to reach it (for error messages and candidate labels).
struct JsonNode<'a> {
    node: tree_sitter::Node<'a>,
    path: String,
}

struct JsonPathMiss {
    prefix: String,
    failing: String,
}

/// Resolve a zoom request against a JSON document.
///
/// The query is resolved in two independent ways and the results compared:
///
/// 1. **Literal first**: the query is matched as an exact top-level key name
///    using the provider's normal symbol resolution. JSON keys may legitimately
///    contain dots, so a literal match always wins outright.
/// 2. **Path walk**: if there is no literal match, the query is split on `.`
///    and walked through the document — object steps by key, array steps by
///    `name[index]` (0-based) or bare `[index]`.
///
/// If both a literal key and a successful path walk resolve to DIFFERENT nodes,
/// the query is ambiguous and both candidates are reported. If they resolve to
/// the same node, the literal match is returned (not an error).
fn resolve_json_zoom(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    source: &ZoomSource<'_>,
    symbol_name: &str,
    context_lines: usize,
    include_callgraph: bool,
    parsed: &JsonZoomParse,
) -> Response {
    let shown = source;
    let source: &str = &shown.text;
    let (tree, lang) = match parsed {
        Ok((tree, lang)) => (tree, *lang),
        Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
    };
    let root = tree.root_node();

    // Literal resolution: exact top-level key via the provider.
    let literal = match ctx.provider().resolve_symbol(path, symbol_name) {
        Ok(matches) => matches,
        Err(crate::error::AftError::SymbolNotFound { .. }) => Vec::new(),
        Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
    };

    // Path resolution: walk the document by segments.
    let path_result = json_path_resolve(source, &root, symbol_name);

    // Both a literal key and a path walk resolved. Compare the literal key's
    // VALUE node against the path-walked node. A plain top-level key like
    // `servers` resolves to the same value node both ways, so it is not
    // ambiguous. A dotted query where a literal key AND a nested path both
    // exist (e.g. `literal.dotted.key`) resolves to different nodes → ambiguous.
    if !literal.is_empty() {
        if let Some(path_node) = path_result.as_ref() {
            let literal_value_node = json_document_value(&root)
                .and_then(|object| json_object_value(source, object, symbol_name));
            let same_node = literal_value_node
                .map(|node| {
                    node.start_position().row == path_node.node.start_position().row
                        && node.start_position().column == path_node.node.start_position().column
                        && node.end_position().row == path_node.node.end_position().row
                        && node.end_position().column == path_node.node.end_position().column
                })
                .unwrap_or(false);
            if !same_node {
                let literal_node = &literal[0].symbol;
                let candidates = vec![
                    serde_json::json!({
                        "name": symbol_name,
                        "kind": symbol_kind_string(&literal_node.kind),
                        "range": literal_node.range.clone(),
                        "signature": literal_node.signature.clone(),
                    }),
                    serde_json::json!({
                        "name": path_node.path.clone(),
                        "kind": "json_path",
                        "range": node_range(&path_node.node),
                        "signature": serde_json::Value::Null,
                    }),
                ];
                return Response::error_with_data(
                    &req.id,
                    "ambiguous_match",
                    deterministic_zoom_refusal(
                        format!(
                            "symbol '{symbol_name}' is ambiguous: a literal key and a JSON path both resolve to different nodes"
                        ),
                        "Choose either the literal key or the dotted JSON path from the listed candidates.",
                    ),
                    serde_json::json!({ "candidates": candidates }),
                );
            }
        }
    }

    // Prefer the literal match when present (literal-first).
    if !literal.is_empty() {
        return render_json_zoom(
            req,
            ctx,
            path,
            shown,
            symbol_name,
            &literal[0].symbol,
            context_lines,
            include_callgraph.then_some((root, lang)),
        );
    }

    // Otherwise use the path walk result.
    if let Some(resolved) = path_result {
        return render_json_zoom(
            req,
            ctx,
            path,
            shown,
            &resolved.path,
            &json_node_to_symbol(&resolved.node, &resolved.path),
            context_lines,
            include_callgraph.then_some((root, lang)),
        );
    }

    // Miss: report the deepest resolved prefix and the failing segment, and
    // suggest sibling keys within the deepest resolved object.
    let (prefix, failing) = json_miss_details(source, &root, symbol_name);
    let mut msg = if prefix.is_empty() {
        format!("symbol '{}' not found: no key `{}`", symbol_name, failing)
    } else {
        format!(
            "symbol '{}' not found: resolved `{}`, no key `{}`",
            symbol_name, prefix, failing
        )
    };
    let sibling_keys = json_sibling_keys(source, &root, &prefix);
    if !sibling_keys.is_empty() {
        let suggestions = suggest_close_symbols(&failing, &sibling_keys, 5);
        if !suggestions.is_empty() {
            msg.push_str(&format!(" — nearest: [{}]", suggestions.join(", ")));
        }
    }
    Response::error(
        &req.id,
        "symbol_not_found",
        deterministic_zoom_refusal(
            msg,
            "Choose a listed sibling key or change the JSON path segment that missed.",
        ),
    )
}

/// Walk a JSON document by a dotted path, returning the deepest resolved node.
///
/// Object steps match keys literally; array steps use `name[index]` (0-based)
/// or bare `[index]`. A segment containing brackets tries the bracket parse
/// only if no literal key of that exact spelling exists.
fn json_path_resolve<'a>(
    source: &str,
    root: &tree_sitter::Node<'a>,
    query: &str,
) -> Option<JsonNode<'a>> {
    json_path_lookup(source, root, query).ok()
}

/// Walk a JSON path while preserving the exact segment at which resolution fails.
///
/// Keeping the miss at the point of failure lets the caller report the actual
/// deepest object rather than guessing that only the final query segment failed.
fn json_path_lookup<'a>(
    source: &str,
    root: &tree_sitter::Node<'a>,
    query: &str,
) -> Result<JsonNode<'a>, JsonPathMiss> {
    let segments = split_json_path(query);
    let Some(first_segment) = segments.first() else {
        return Err(JsonPathMiss {
            prefix: String::new(),
            failing: query.to_string(),
        });
    };

    // The document root must be an object for keyed access. JSONC comments can
    // precede this value, so select the first non-comment child rather than the
    // first named child unconditionally.
    let Some(mut current) = json_document_value(root) else {
        return Err(JsonPathMiss {
            prefix: String::new(),
            failing: first_segment.clone(),
        });
    };
    if current.kind() != "object" {
        return Err(JsonPathMiss {
            prefix: String::new(),
            failing: first_segment.clone(),
        });
    }

    let mut resolved_path = String::new();
    for segment in &segments {
        let (key, array_index) = parse_json_segment(segment);
        let next = if let Some(array_index) = array_index {
            // A segment like `servers[0]` first resolves the key to the array
            // node, then indexes into it. A bare `[0]` indexes the current node.
            let array = match key {
                Some(key) => json_object_value(source, current, key),
                None => Some(current),
            };
            array.and_then(|array| json_array_element(array, array_index))
        } else {
            key.and_then(|key| json_object_value(source, current, key))
        };
        let Some(next) = next else {
            return Err(JsonPathMiss {
                prefix: resolved_path,
                failing: segment.clone(),
            });
        };

        if resolved_path.is_empty() {
            resolved_path = segment.clone();
        } else {
            resolved_path.push('.');
            resolved_path.push_str(segment);
        }
        current = next;
    }

    Ok(JsonNode {
        node: current,
        path: resolved_path,
    })
}

/// Split a JSON path query into segments on `.`, preserving bracket groups.
fn split_json_path(query: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for character in query.chars() {
        match character {
            '[' => {
                depth += 1;
                current.push(character);
            }
            ']' => {
                depth = depth.saturating_sub(1);
                current.push(character);
            }
            '.' if depth == 0 => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

/// Parse a single path segment into an optional object key and optional array index.
///
/// A segment like `servers[0]` yields key `servers` and index `0`; a bare `[0]`
/// yields no key and index `0`; a plain `host` yields key `host` and no index.
fn parse_json_segment(segment: &str) -> (Option<&str>, Option<usize>) {
    if let Some(open) = segment.find('[') {
        if segment.ends_with(']') {
            let key = if open == 0 {
                None
            } else {
                Some(&segment[..open])
            };
            let index_text = &segment[open + 1..segment.len() - 1];
            if let Ok(index) = index_text.parse::<usize>() {
                return (key, Some(index));
            }
        }
    }
    (Some(segment), None)
}

/// Return the value node for a key in a JSON object, or `None` if absent.
fn json_object_value<'a>(
    source: &str,
    object: tree_sitter::Node<'a>,
    key: &str,
) -> Option<tree_sitter::Node<'a>> {
    if object.kind() != "object" {
        return None;
    }
    let mut cursor = object.walk();
    for pair in object.named_children(&mut cursor) {
        if pair.kind() != "pair" {
            continue;
        }
        let Some(key_node) = pair.child_by_field_name("key") else {
            continue;
        };
        if node_text(source, &key_node).trim_matches('"') == key {
            return pair.child_by_field_name("value");
        }
    }
    None
}

/// Return the element at a 0-based index in a JSON array, or `None` if out of range.
fn json_array_element<'a>(
    array: tree_sitter::Node<'a>,
    index: usize,
) -> Option<tree_sitter::Node<'a>> {
    if array.kind() != "array" {
        return None;
    }
    let mut cursor = array.walk();
    for (seen, element) in array.named_children(&mut cursor).enumerate() {
        if seen == index {
            return Some(element);
        }
    }
    None
}

/// Build a `Symbol` from a resolved JSON node for rendering.
fn json_node_to_symbol(node: &tree_sitter::Node, path: &str) -> Symbol {
    Symbol {
        name: path.to_string(),
        kind: SymbolKind::Variable,
        range: node_range(node),
        signature: None,
        scope_chain: vec![],
        exported: false,
        parent: None,
    }
}

/// Render a resolved JSON node as a zoom response, mirroring a top-level zoom.
fn render_json_zoom(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    source: &ZoomSource<'_>,
    name: &str,
    target: &Symbol,
    context_lines: usize,
    callgraph: Option<(tree_sitter::Node, LangId)>,
) -> Response {
    let start = target.range.start_line as usize;
    let end = target.range.end_line as usize;

    let content = source.body(start, end);
    let context_before = source.lines_before(start, context_lines);
    let context_after = source.lines_after(end, context_lines);
    let source: &str = &source.text;

    // The call annotations below come from this file's own syntax tree and
    // are always computed. When the callgraph index is not ready, zoom adds an
    // explicit `callgraph` field with its status so the reader knows no
    // index-backed (cross-file) information is included.
    let callgraph_unavailable = if callgraph.is_some() {
        unavailable_callgraph_field(ctx)
    } else {
        None
    };
    let (calls_out, called_by) = if let Some((root, lang)) = callgraph {
        let all_symbols = match crate::parser::list_symbols_shared(
            ctx.provider(),
            path,
            cfg!(feature = "wasm-grammars"),
        ) {
            Ok(s) => s,
            Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
        };
        let known_names: Vec<&str> = all_symbols.iter().map(|s| s.name.as_str()).collect();
        let all_file_calls = extract_calls_with_ranges(source, root, lang);
        let signature_byte_start =
            line_col_to_byte(source, target.range.start_line, target.range.start_col);
        let signature_byte_end =
            line_col_to_byte(source, target.range.end_line, target.range.end_col);
        let (target_byte_start, target_byte_end) =
            symbol_body_byte_range(root, signature_byte_start, signature_byte_end)
                .unwrap_or((signature_byte_start, signature_byte_end));
        let calls_out = dedupe_call_refs_by_name(
            all_file_calls
                .iter()
                .filter(|call| {
                    call.start_byte >= target_byte_start
                        && call.end_byte <= target_byte_end
                        && known_names.contains(&call.name.as_str())
                        && call.name != target.name
                })
                .map(|call| CallRef {
                    name: call.name.clone(),
                    line: call.line,
                    extra_count: 0,
                })
                .collect(),
        );
        (calls_out, Vec::new())
    } else {
        (Vec::new(), Vec::new())
    };

    let resp = ZoomResponse {
        name: name.to_string(),
        kind: symbol_kind_string(&target.kind),
        range: target.range.clone(),
        content,
        context_before,
        context_after,
        annotations: Annotations {
            calls_out,
            called_by,
            other_calls: 0,
        },
    };

    match serde_json::to_value(&resp) {
        Ok(mut resp_json) => {
            if let Some(unavailable) = callgraph_unavailable {
                resp_json["callgraph"] = unavailable;
            }
            Response::success(&req.id, resp_json)
        }
        Err(err) => Response::error(
            &req.id,
            "internal_error",
            format!("zoom: failed to serialize response: {err}"),
        ),
    }
}

/// Compute the deepest resolved prefix and the failing segment for a miss message.
///
/// The path walker records the first segment that cannot be resolved, so a
/// multi-segment miss names the real failing segment and its nearest resolved
/// object.
fn json_miss_details(source: &str, root: &tree_sitter::Node, query: &str) -> (String, String) {
    match json_path_lookup(source, root, query) {
        Err(miss) => (miss.prefix, miss.failing),
        Ok(_) => (String::new(), String::new()),
    }
}

/// Return the sibling keys of the deepest resolved object for a miss message.
///
/// For a single-segment query the "deepest resolved object" is the document
/// root; for a multi-segment query it is the object reached by the prefix.
fn json_sibling_keys(source: &str, root: &tree_sitter::Node, prefix: &str) -> Vec<String> {
    let object = if prefix.is_empty() {
        json_document_value(root)
    } else {
        json_path_resolve(source, root, prefix).map(|resolved| resolved.node)
    };
    let Some(object) = object else {
        return Vec::new();
    };
    if object.kind() != "object" {
        return Vec::new();
    }
    let mut keys = Vec::new();
    let mut cursor = object.walk();
    for pair in object.named_children(&mut cursor) {
        if pair.kind() != "pair" {
            continue;
        }
        if let Some(key_node) = pair.child_by_field_name("key") {
            let key = node_text(source, &key_node).trim_matches('"').to_string();
            if !key.is_empty() {
                keys.push(key);
            }
        }
    }
    keys
}

/// Build a `Range` from a tree-sitter node (0-indexed, matching `Symbol::range`).
fn node_range(node: &tree_sitter::Node) -> Range {
    let start = node.start_position();
    let end = node.end_position();
    Range {
        start_line: start.row as u32,
        start_col: start.column as u32,
        end_line: end.row as u32,
        end_col: end.column as u32,
    }
}

/// Keep document headings' raw labels for outline fidelity while allowing zoom to use
/// human-readable labels, section prefixes, or anchors without affecting code symbols.
fn resolve_heading_symbols(
    provider: &dyn LanguageProvider,
    path: &Path,
    query: &str,
    anchor_line: Option<u32>,
) -> Result<Vec<SymbolMatch>, crate::error::AftError> {
    let mut headings: Vec<SymbolMatch> =
        crate::parser::list_symbols_shared(provider, path, cfg!(feature = "wasm-grammars"))?
            .iter()
            .filter(|symbol| symbol.kind == SymbolKind::Heading)
            .cloned()
            .map(|symbol| SymbolMatch {
                file: path.display().to_string(),
                symbol,
            })
            .collect();
    // The line picks the heading first. Matching the name first could prefer
    // another heading and leave nothing on that line.
    retain_zoom_line(&mut headings, anchor_line);

    let anchors = if query.starts_with('#') {
        provider.heading_anchors(path)?
    } else {
        Vec::new()
    };

    Ok(match_heading_identity(&headings, query, &anchors))
}

fn match_heading_identity(
    headings: &[SymbolMatch],
    query: &str,
    anchors: &[HeadingAnchor],
) -> Vec<SymbolMatch> {
    // Tier 1: full-name match with the explicit id included. A query that names
    // a heading exactly (for example `FAQ [#first]`) selects only that heading,
    // even when other headings share the same stripped title. The name as
    // displayed comes second: `3. FAQ` tells two numbered FAQ headings apart.
    let named = |is_name: &dyn Fn(&Symbol) -> bool| -> Vec<SymbolMatch> {
        headings
            .iter()
            .filter(|candidate| is_name(&candidate.symbol))
            .cloned()
            .collect()
    };
    let mut full = named(&|symbol| heading_identity_is_full_name(symbol, query));
    if full.is_empty() {
        full = named(&|symbol| {
            visible_heading_label(&symbol.name) == query
                || visible_heading_label(&qualified_heading_name(symbol)) == query
        });
    }
    if !full.is_empty() {
        return full;
    }

    if let Some(anchor_query) = query.strip_prefix('#') {
        // Tier 2: explicit-id match for `#id`, unioned with the slug fallback.
        // Heading anchors from the provider and trailing explicit ids
        // (`[#id]` / `{#id}`) join the slug matches so a duplicated id stays
        // ambiguous and an explicit id colliding with another heading's text
        // slug stays ambiguous too. Slug matches that carry a different
        // explicit id are left out: they already have their own anchor and
        // must not make another heading's anchor ambiguous.
        let mut matches: Vec<_> = headings
            .iter()
            .filter(|candidate| {
                anchors.iter().any(|anchor| {
                    anchor.id == anchor_query
                        && anchor.start_line == candidate.symbol.range.start_line
                        && anchor.start_col == candidate.symbol.range.start_col
                })
            })
            .cloned()
            .collect();

        for candidate in headings.iter().filter(|candidate| {
            explicit_heading_anchor_id(&candidate.symbol.name).as_deref() == Some(anchor_query)
        }) {
            if !matches.iter().any(|existing| {
                existing.file == candidate.file && existing.symbol == candidate.symbol
            }) {
                matches.push(candidate.clone());
            }
        }

        let normalized_query = normalize_heading_label(query);
        let query_slug = slugify_heading_label(&normalized_query);
        if query_slug.is_empty() {
            return matches;
        }
        let explicit_present = !matches.is_empty();
        for candidate in headings
            .iter()
            .filter(|candidate| heading_identity_has_slug(&candidate.symbol, &query_slug))
        {
            if matches.iter().any(|existing| {
                existing.file == candidate.file && existing.symbol == candidate.symbol
            }) {
                continue;
            }
            if explicit_present
                && heading_has_conflicting_explicit_id(candidate, anchors, anchor_query)
            {
                continue;
            }
            matches.push(candidate.clone());
        }
        return matches;
    }

    // Tier 2 for queries carrying their own trailing explicit id: when the raw
    // full name missed (for example extra spacing), a whitespace-normalized
    // full-name match still names one heading, so it runs before the id-only
    // fallback that would otherwise select every heading sharing the id as
    // ambiguous.
    if let Some((_, query_id)) = split_trailing_explicit_anchor(query) {
        let normalized_full_query = normalize_heading_label(query);
        let normalized_full: Vec<_> = headings
            .iter()
            .filter(|candidate| {
                normalize_heading_label(&candidate.symbol.name) == normalized_full_query
                    || normalize_heading_label(&qualified_heading_name(&candidate.symbol))
                        == normalized_full_query
            })
            .cloned()
            .collect();
        if !normalized_full.is_empty() {
            return normalized_full;
        }
        let id_matches: Vec<_> = headings
            .iter()
            .filter(|candidate| {
                explicit_heading_anchor_id(&candidate.symbol.name).as_deref() == Some(query_id)
            })
            .cloned()
            .collect();
        if !id_matches.is_empty() {
            return id_matches;
        }
    }

    let exact: Vec<_> = headings
        .iter()
        .filter(|candidate| heading_identity_is_exact(&candidate.symbol, query))
        .cloned()
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    let normalized_query = normalize_heading_label(query);
    if normalized_query.is_empty() {
        return Vec::new();
    }

    let normalized: Vec<_> = headings
        .iter()
        .filter(|candidate| heading_identity_is_normalized(&candidate.symbol, &normalized_query))
        .cloned()
        .collect();
    if !normalized.is_empty() {
        return normalized;
    }

    let folded_query = normalized_query.to_lowercase();
    let case_insensitive: Vec<_> = headings
        .iter()
        .filter(|candidate| heading_identity_is_case_insensitive(&candidate.symbol, &folded_query))
        .cloned()
        .collect();
    if !case_insensitive.is_empty() {
        return case_insensitive;
    }

    let query_slug = slugify_heading_label(&normalized_query);
    if query_slug.is_empty() {
        return Vec::new();
    }

    headings
        .iter()
        .filter(|candidate| heading_identity_has_slug(&candidate.symbol, &query_slug))
        .cloned()
        .collect()
}

fn qualified_heading_name(symbol: &Symbol) -> String {
    if symbol.scope_chain.is_empty() {
        return symbol.name.clone();
    }
    format!("{}.{}", symbol.scope_chain.join("."), symbol.name)
}

/// Splits a trailing explicit anchor suffix (`[#id]` or `{#id}`) into its base
/// title and id. This single parser backs both the title-stripping and the
/// id-matching helpers so the two cannot disagree about what counts as a suffix.
fn split_trailing_explicit_anchor(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_end();
    for (open, close) in [('[', ']'), ('{', '}')] {
        if !trimmed.ends_with(close) {
            continue;
        }
        let open_pos = trimmed.rfind(open)?;
        let inner = trimmed[open_pos + open.len_utf8()..trimmed.len() - close.len_utf8()].trim();
        let rest = inner.strip_prefix('#')?.trim();
        let id = rest.split_whitespace().next().unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let prefix = trimmed[..open_pos].trim_end();
        return Some((prefix, id));
    }
    None
}

fn strip_trailing_heading_anchor_suffix(input: &str) -> &str {
    let mut current = input.trim_end();
    loop {
        let Some((base, _)) = split_trailing_explicit_anchor(current) else {
            return current;
        };
        if base.is_empty() {
            return current;
        }
        current = base;
    }
}

fn explicit_heading_anchor_id(name: &str) -> Option<String> {
    split_trailing_explicit_anchor(name).map(|(_, id)| id.to_string())
}

/// True when a slug candidate carries an explicit anchor id different from the
/// `#id` query. Such a heading already has its own anchor, so it must not join
/// the slug fallback and make another heading's anchor ambiguous. Headings
/// with no explicit id, or whose explicit id equals the query, are kept.
fn heading_has_conflicting_explicit_id(
    candidate: &SymbolMatch,
    anchors: &[HeadingAnchor],
    anchor_query: &str,
) -> bool {
    let trailing = explicit_heading_anchor_id(&candidate.symbol.name);
    if trailing.as_deref() == Some(anchor_query) {
        return false;
    }
    let mut has_provider_anchor = false;
    for anchor in anchors.iter().filter(|anchor| {
        anchor.start_line == candidate.symbol.range.start_line
            && anchor.start_col == candidate.symbol.range.start_col
    }) {
        has_provider_anchor = true;
        if anchor.id == anchor_query {
            return false;
        }
    }
    trailing.is_some() || has_provider_anchor
}

fn qualified_heading_base_name(symbol: &Symbol) -> String {
    if symbol.scope_chain.is_empty() {
        return strip_trailing_heading_anchor_suffix(&symbol.name).to_string();
    }
    let mut parts: Vec<&str> = symbol
        .scope_chain
        .iter()
        .map(|scope| strip_trailing_heading_anchor_suffix(scope))
        .collect();
    parts.push(strip_trailing_heading_anchor_suffix(&symbol.name));
    parts.join(".")
}

fn normalize_heading_base_label(input: &str) -> String {
    normalize_heading_label(strip_trailing_heading_anchor_suffix(input))
}

fn normalize_qualified_heading_base(symbol: &Symbol) -> String {
    normalize_heading_label(&qualified_heading_base_name(symbol))
}

/// Raw full-name equality with the explicit id included. This is the first
/// match tier: it selects one heading even when several share a stripped title.
fn heading_identity_is_full_name(symbol: &Symbol, query: &str) -> bool {
    symbol.name == query || qualified_heading_name(symbol) == query
}

fn heading_identity_is_exact(symbol: &Symbol, query: &str) -> bool {
    if symbol.name == query || qualified_heading_name(symbol) == query {
        return true;
    }
    let query_base = strip_trailing_heading_anchor_suffix(query);
    let symbol_base = strip_trailing_heading_anchor_suffix(&symbol.name);
    if !symbol_base.is_empty() && (symbol_base == query || symbol_base == query_base) {
        return true;
    }
    let qualified_base = qualified_heading_base_name(symbol);
    !qualified_base.is_empty() && (qualified_base == query || qualified_base == query_base)
}

fn heading_identity_is_normalized(symbol: &Symbol, query: &str) -> bool {
    if normalize_heading_label(&symbol.name) == query
        || normalize_heading_label(&qualified_heading_name(symbol)) == query
    {
        return true;
    }
    let query_base = normalize_heading_label(strip_trailing_heading_anchor_suffix(query));
    normalize_heading_base_label(&symbol.name) == query
        || normalize_qualified_heading_base(symbol) == query
        || normalize_heading_base_label(&symbol.name) == query_base
        || normalize_qualified_heading_base(symbol) == query_base
}

fn heading_identity_is_case_insensitive(symbol: &Symbol, query: &str) -> bool {
    if normalize_heading_label(&symbol.name).to_lowercase() == query
        || normalize_heading_label(&qualified_heading_name(symbol)).to_lowercase() == query
    {
        return true;
    }
    let query_base = normalize_heading_label(strip_trailing_heading_anchor_suffix(query));
    let query_base = query_base.to_lowercase();
    normalize_heading_base_label(&symbol.name).to_lowercase() == query
        || normalize_qualified_heading_base(symbol).to_lowercase() == query
        || normalize_heading_base_label(&symbol.name).to_lowercase() == query_base
        || normalize_qualified_heading_base(symbol).to_lowercase() == query_base
}

fn heading_identity_has_slug(symbol: &Symbol, query_slug: &str) -> bool {
    if slugify_heading_label(&normalize_heading_label(&symbol.name)) == query_slug
        || slugify_heading_label(&normalize_heading_label(&qualified_heading_name(symbol)))
            == query_slug
    {
        return true;
    }
    slugify_heading_label(&normalize_heading_base_label(&symbol.name)) == query_slug
        || slugify_heading_label(&normalize_qualified_heading_base(symbol)) == query_slug
}

/// The heading as a page shows it: link text without its target, and
/// backslash escapes resolved. Inside a code span both are literal text.
pub(super) fn visible_heading_label(input: &str) -> String {
    let delinked = strip_markdown_links(input);
    let mut visible = String::with_capacity(delinked.len());
    let mut rest = delinked.as_str();
    while let Some(character) = rest.chars().next() {
        if let Some(length) = code_span_length(rest) {
            visible.push_str(&rest[..length]);
            rest = &rest[length..];
            continue;
        }
        if character == '`' {
            // An unclosed run of backticks is plain text.
            let after = rest.trim_start_matches('`');
            visible.push_str(&rest[..rest.len() - after.len()]);
            rest = after;
            continue;
        }
        rest = &rest[character.len_utf8()..];
        match rest.chars().next() {
            Some(escaped) if character == '\\' && escaped.is_ascii_punctuation() => {
                visible.push(escaped);
                rest = &rest[escaped.len_utf8()..];
            }
            _ => visible.push(character),
        }
    }
    visible
}

/// Length of the code span that `input` starts with. A span ends at the next
/// run of exactly as many backticks as opened it.
fn code_span_length(input: &str) -> Option<usize> {
    let fence = input.len() - input.trim_start_matches('`').len();
    if fence == 0 {
        return None;
    }
    let mut end = fence;
    while let Some(next) = input[end..].find('`') {
        let run = &input[end + next..];
        let length = run.len() - run.trim_start_matches('`').len();
        end += next + length;
        if length == fence {
            return Some(end);
        }
    }
    None
}

fn normalize_heading_label(input: &str) -> String {
    let mut value = collapse_heading_whitespace(&visible_heading_label(input));

    // A label can contain both a document prefix and a decorative symbol cluster.
    // Repeat the small cleanup sequence so either order is handled consistently.
    for _ in 0..4 {
        let mut next = value.as_str();
        let without_heading_markers = next.trim_start_matches('#').trim_start();
        if without_heading_markers != next {
            next = without_heading_markers;
        }
        if let Some(rest) = strip_heading_html_prefix(next) {
            next = rest;
        }
        if let Some(rest) = strip_leading_section_prefix(next) {
            next = rest;
        }
        if let Some(rest) = strip_leading_symbol_cluster(next) {
            next = rest;
        }

        let collapsed = collapse_heading_whitespace(next);
        if collapsed == value {
            break;
        }
        value = collapsed;
    }

    value
}

fn collapse_heading_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_markdown_links(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;

    while let Some(relative_open) = input[cursor..].find(['[', '`']) {
        let open = cursor + relative_open;
        if input.as_bytes()[open] == b'`' {
            let run = input[open..].len() - input[open..].trim_start_matches('`').len();
            let end = if is_backslash_escaped(input, open) {
                open + 1
            } else {
                open + code_span_length(&input[open..]).unwrap_or(run)
            };
            output.push_str(&input[cursor..end]);
            cursor = end;
            continue;
        }
        if is_backslash_escaped(input, open) {
            output.push_str(&input[cursor..=open]);
            cursor = open + 1;
            continue;
        }
        let Some(close) = find_matching_delimiter(input, open, b'[', b']') else {
            output.push_str(&input[cursor..]);
            return output;
        };

        if input.as_bytes().get(close + 1) != Some(&b'(') {
            output.push_str(&input[cursor..=close]);
            cursor = close + 1;
            continue;
        }

        let target_open = close + 1;
        let Some(target_close) = find_matching_delimiter(input, target_open, b'(', b')') else {
            output.push_str(&input[cursor..]);
            return output;
        };

        output.push_str(&input[cursor..open]);
        output.push_str(&input[open + 1..close]);
        cursor = target_close + 1;
    }

    output.push_str(&input[cursor..]);
    output
}

fn is_backslash_escaped(input: &str, index: usize) -> bool {
    let before = input.as_bytes()[..index].iter().rev();
    before.take_while(|byte| **byte == b'\\').count() % 2 == 1
}

fn find_matching_delimiter(input: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut depth = 0;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        // A bracket in a code span doesn't close a link label. A link target
        // has no code spans, so a backtick there is an ordinary character.
        if byte == b'`' && open == b'[' && !is_backslash_escaped(input, index) {
            let run = bytes[index..].iter().take_while(|byte| **byte == b'`');
            index += code_span_length(&input[index..]).unwrap_or(run.count());
            continue;
        }
        if (byte == open || byte == close) && !is_backslash_escaped(input, index) {
            if byte == open {
                depth += 1;
            } else {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
        }
        index += 1;
    }
    None
}

fn strip_heading_html_prefix(input: &str) -> Option<&str> {
    let input = input.trim_start();
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'<') {
        return None;
    }

    let mut index = 1;
    if bytes.get(index) == Some(&b'/') {
        index += 1;
    }
    if !matches!(bytes.get(index), Some(b'h' | b'H')) {
        return None;
    }
    index += 1;
    if !matches!(bytes.get(index), Some(b'1'..=b'6')) {
        return None;
    }

    let end = input.find('>')?;
    let rest = input[end + 1..].trim_start();
    if rest.chars().any(|character| character.is_alphanumeric()) {
        Some(rest)
    } else {
        None
    }
}

fn strip_leading_section_prefix(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    let mut index = 0;
    let mut saw_dot = false;

    if !bytes
        .first()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }

    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_alphanumeric() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'.') {
            break;
        }
        saw_dot = true;
        index += 1;
        if bytes
            .get(index)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            let rest = input[index..].trim_start();
            return if rest.chars().any(|character| character.is_alphanumeric()) {
                Some(rest)
            } else {
                None
            };
        }
        if !bytes
            .get(index)
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        {
            return None;
        }
    }

    if saw_dot
        && bytes
            .get(index)
            .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        let rest = input[index..].trim_start();
        if rest.chars().any(|character| character.is_alphanumeric()) {
            return Some(rest);
        }
    }
    None
}

fn strip_leading_symbol_cluster(input: &str) -> Option<&str> {
    let first_text = input
        .char_indices()
        .find(|(_, character)| character.is_alphanumeric())
        .map(|(index, _)| index)?;
    if first_text == 0 {
        return None;
    }

    let rest = &input[first_text..];
    if rest.chars().any(|character| character.is_alphanumeric()) {
        Some(rest)
    } else {
        None
    }
}

fn slugify_heading_label(label: &str) -> String {
    let mut slug = String::new();
    let mut pending_separator = false;

    for character in label.chars() {
        if character.is_alphanumeric() {
            if pending_separator && !slug.is_empty() {
                slug.push('-');
            }
            for lowercase in character.to_lowercase() {
                slug.push(lowercase);
            }
            pending_separator = false;
        } else if !slug.is_empty() {
            pending_separator = true;
        }
    }

    slug
}

/// Extract call expression names within a byte range of the AST.
///
/// Delegates to `crate::calls::extract_calls_in_range`.
#[cfg(test)]
fn extract_calls_in_range(
    source: &str,
    root: tree_sitter::Node,
    byte_start: usize,
    byte_end: usize,
    lang: LangId,
) -> Vec<(String, u32)> {
    crate::calls::extract_calls_in_range(source, root, byte_start, byte_end, lang)
}

fn symbol_body_byte_range(
    root: tree_sitter::Node,
    byte_start: usize,
    byte_end: usize,
) -> Option<(usize, usize)> {
    let node = smallest_node_covering_range(root, byte_start, byte_end)?;
    let mut current = Some(node);
    while let Some(node) = current {
        // A leading doc comment can make the smallest covering node the whole
        // file or an enclosing function. Neither is the selected declaration.
        // Only expand a signature to a body that starts inside the supplied
        // range; never widen it to an enclosing symbol or the entire file.
        if is_symbol_body_node(node.kind()) && node.start_byte() >= byte_start {
            return Some((node.start_byte(), node.end_byte()));
        }
        current = node.parent();
    }
    Some((byte_start, byte_end))
}

fn smallest_node_covering_range<'tree>(
    node: tree_sitter::Node<'tree>,
    byte_start: usize,
    byte_end: usize,
) -> Option<tree_sitter::Node<'tree>> {
    if node.start_byte() > byte_start || node.end_byte() < byte_end {
        return None;
    }

    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if let Some(found) = smallest_node_covering_range(child, byte_start, byte_end) {
                return Some(found);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }

    Some(node)
}

fn is_symbol_body_node(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "generator_function_declaration"
            | "function_expression"
            | "generator_function"
            | "arrow_function"
            | "method_definition"
            | "class_declaration"
            | "abstract_class_declaration"
            | "class"
            | "lexical_declaration"
            | "function_definition"
            | "class_definition"
            | "decorated_definition"
            | "function_item"
            | "impl_item"
            | "method_declaration"
    )
}

fn extract_calls_with_ranges(source: &str, root: tree_sitter::Node, lang: LangId) -> Vec<RawCall> {
    let mut results = Vec::new();
    let call_kinds = crate::calls::call_node_kinds(lang);
    collect_calls_with_ranges(root, source, &call_kinds, &mut results);
    results
}

fn collect_calls_with_ranges(
    node: tree_sitter::Node,
    source: &str,
    call_kinds: &[&str],
    results: &mut Vec<RawCall>,
) {
    if call_kinds.contains(&node.kind()) {
        if let Some(name) = crate::calls::extract_callee_name(&node, source) {
            results.push(RawCall {
                full_callee: crate::calls::extract_full_callee(&node, source)
                    .unwrap_or_else(|| name.clone()),
                name,
                line: node.start_position().row as u32 + 1,
                start_byte: node.start_byte(),
                end_byte: node.end_byte(),
            });
        }
    }

    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            collect_calls_with_ranges(cursor.node(), source, call_kinds, results);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn h_header_zoom_source_language_uses_displayed_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("widget.h");
        std::fs::write(&path, "int old_c_function(void);\n").unwrap();
        let (tree, language) = super::zoom_parse_source(
            &path,
            "template <typename T> class Widget { public: T run(T value); };\n",
        )
        .unwrap();
        assert_eq!(language, crate::parser::LangId::Cpp);
        assert!(!tree.root_node().has_error());
    }

    use super::*;
    use crate::config::Config;
    use crate::context::AppContext;
    use crate::parser::TreeSitterProvider;
    use std::path::PathBuf;

    fn fixture_path(name: &str) -> PathBuf {
        crate::test_support::manifest_dir()
            .parent()
            .unwrap()
            .join("aft")
            .join("tests")
            .join("fixtures")
            .join(name)
    }

    fn make_ctx() -> AppContext {
        crate::test_context(Box::new(TreeSitterProvider::new()), Config::default())
    }

    fn zoom_fixture(ctx: &AppContext, path: &Path, symbol: &str) -> serde_json::Value {
        let req = make_zoom_request("zoom-fixture", path.to_str().unwrap(), symbol, None);
        serde_json::to_value(handle_zoom(&req, ctx)).unwrap()
    }

    #[test]
    fn zoom_swift_selectors_match_arity_and_external_labels() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_selectors.swift");
        for (selector, declaration) in [
            ("DataRequest.validate()", "func validate()"),
            ("validate(statusCode:)", "func validate(statusCode:"),
            ("validate(contentType:)", "func validate(contentType value:"),
            ("resume()", "func resume()"),
            ("task(for:using:)", "for input: String,"),
            ("task(_:using:)", "func task(_ input:"),
            (
                "perform(_ request: Request",
                "func perform(_ request: Request)",
            ),
            (
                "URLRequestConvertible.asURLRequest()",
                "func asURLRequest() throws -> String",
            ),
            ("ConcreteRequest.asURLRequest()", "return \"concrete\""),
            ("RequestConvertible.asURLRequest()", "return \"nested\""),
        ] {
            let response = zoom_fixture(&ctx, &path, selector);
            assert_eq!(response["success"], true, "{selector}: {response}");
            assert!(
                response["content"].as_str().unwrap().contains(declaration),
                "{selector}: {response}"
            );
        }
        assert_eq!(
            zoom_fixture(&ctx, &path, "URLRequestConvertible.asURLRequest()")["content"]
                .as_str()
                .unwrap()
                .trim(),
            "func asURLRequest() throws -> String"
        );
        for selector in [
            "task(using:for:)",
            "task(for:)",
            "task()",
            "validate(value:)",
        ] {
            let response = zoom_fixture(&ctx, &path, selector);
            assert_eq!(
                response["code"], "symbol_not_found",
                "{selector}: {response}"
            );
        }
    }

    #[test]
    fn zoom_swift_same_line_anchored_selectors_filter_labels_before_qualified_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owners.swift");
        let source = "struct Views { func held(using x: Int) {} }; func held(other x: Int) {}\n";
        std::fs::write(&path, source).unwrap();
        let ctx = make_ctx();
        for (selector, declaration) in [
            ("held(using:)#L1", "func held(using"),
            ("held(other:)#L1", "func held(other"),
        ] {
            let result = zoom_fixture(&ctx, &path, selector);
            assert_eq!(result["success"], true, "{selector}: {result}");
            assert_ne!(result["kind"], "ambiguous_symbol", "{selector}: {result}");
            assert_eq!(
                result["range"]["start_col"],
                source.find(declaration).unwrap() + 1,
                "{selector}: {result}"
            );
        }

        let same_labels =
            "struct Views { func held(using x: Int) {} }; func held(using x: Int) {}\n";
        let same_labels_path = dir.path().join("same_labels.swift");
        std::fs::write(&same_labels_path, same_labels).unwrap();
        let result = zoom_fixture(&ctx, &same_labels_path, "held(using:)#L1");
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(
            result["range"]["start_col"],
            same_labels.rfind("func held(using").unwrap() + 1,
            "{result}"
        );
    }

    #[test]
    fn zoom_swift_normalizes_pasted_declarations_in_order() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_selectors.swift");
        for (paste, expected) in [
            ("_response<Serializer", "_response(queue:using:)"),
            (
                "validate<S: Sequence>(statusCode acceptableStatusCodes",
                "validate(statusCode:)",
            ),
            ("task(_ request:using:)", "task(_:using:)"),
            ("task<T>(for input", "task(for:using:)"),
            ("task<T>(for:", "task(for:using:)"),
            (
                "task<T: Sequence<Map<A, B>>>(for value: [String: (Int, Int)], using callback: (String) -> T)",
                "Session::task(for:using:)",
            ),
            ("Transport::Packet.send()", "Transport.Packet.send()"),
        ] {
            let expected = zoom_fixture(&ctx, &path, expected);
            let response = zoom_fixture(&ctx, &path, paste);
            assert_eq!(response["success"], true, "{paste}: {response}");
            assert_eq!(response["range"], expected["range"], "{paste}: {response}");
            assert_eq!(response["content"], expected["content"], "{paste}: {response}");
        }

        let no_label = zoom_fixture(&ctx, &path, "task(wrong:");
        assert_eq!(no_label["code"], "symbol_not_found", "{no_label}");
        let fallback = zoom_fixture(&ctx, &path, "task(wrong label: Int)");
        assert_eq!(fallback["kind"], "ambiguous_symbol", "{fallback}");
        assert_eq!(
            fallback["candidates"].as_array().unwrap().len(),
            2,
            "{fallback}"
        );
    }

    #[test]
    fn zoom_swift_preserves_pasted_types_that_distinguish_overloads() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_selectors.swift");
        for (paste, declaration) in [
            ("check(using value: Int", "func check(using value: Int)"),
            (
                "check(using value: String)",
                "func check(using value: String)",
            ),
            (
                "InitializerExample.init(using value: Int",
                "init(using value: Int)",
            ),
        ] {
            let response = zoom_fixture(&ctx, &path, paste);
            assert_eq!(response["success"], true, "{paste}: {response}");
            let content = response["content"].as_str().unwrap();
            assert_eq!(content.trim(), format!("{declaration} {{}}"), "{paste}");
        }
    }

    #[test]
    fn zoom_swift_mismatched_selectors_suggest_pasteable_overloads() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_selectors.swift");
        for (miss, expected) in [
            (
                "DataRequest.validate(_:)",
                vec![
                    "DataRequest.validate(statusCode:)",
                    "DataRequest.validate(contentType:)",
                    "DataRequest.validate()",
                ],
            ),
            (
                "check(wrong:)",
                vec!["check(using:)#L36", "check(using:)#L37"],
            ),
        ] {
            let response = zoom_fixture(&ctx, &path, miss);
            assert_eq!(response["code"], "symbol_not_found", "{response}");
            let message = response["message"].as_str().unwrap();
            let selectors: Vec<_> = message.split('`').skip(1).step_by(2).collect();
            assert_eq!(selectors, expected, "{response}");
            for selector in selectors {
                let retry = zoom_fixture(&ctx, &path, selector);
                assert_eq!(retry["success"], true, "{selector}: {retry}");
                assert_ne!(retry["kind"], AMBIGUOUS_SYMBOL_KIND, "{selector}: {retry}");
            }
        }
    }

    #[test]
    fn zoom_swift_overload_anchors_round_trip() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_selectors.swift");
        for (query, expected) in [
            ("DataRequest.validate", 3),
            ("validate()", 2),
            ("check(using:)", 2),
        ] {
            let menu = zoom_fixture(&ctx, &path, query);
            assert_eq!(menu["kind"], "ambiguous_symbol", "{menu}");
            let candidates = menu["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), expected, "{menu}");
            for candidate in candidates {
                let selector = candidate["qualified_name"].as_str().unwrap();
                assert!(selector.contains("#L"), "{menu}");
                let response = zoom_fixture(&ctx, &path, selector);
                assert_eq!(response["success"], true, "{selector}: {response}");
                assert_eq!(
                    response["range"], candidate["range"],
                    "{selector}: {response}"
                );
            }
        }

        let response = zoom_fixture(&ctx, &path, "DataRequest.validate#L4");
        assert_eq!(response["success"], true, "{response}");
        let content = response["content"].as_str().unwrap();
        assert!(
            content.contains("/// Validates a status code."),
            "{content}"
        );
        assert!(content.contains("@discardableResult"), "{content}");
        assert!(content.contains("func validate(statusCode:"), "{content}");
    }

    #[test]
    fn zoom_swift_nested_owner_alias_anchors_round_trip() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_selectors.swift");
        let menu = zoom_fixture(&ctx, &path, "Packet.send");
        assert_eq!(menu["kind"], "ambiguous_symbol", "{menu}");
        let candidates = menu["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{menu}");
        for candidate in candidates {
            let selector = candidate["qualified_name"].as_str().unwrap();
            let response = zoom_fixture(&ctx, &path, selector);
            assert_eq!(
                response["range"], candidate["range"],
                "{selector}: {response}"
            );
        }
    }

    #[test]
    fn reply_quality_zoom_counts_ambiguity_without_numbering_the_menu() {
        let ctx = make_ctx();
        let file = fixture_path("zoom_ambiguous_publish.ts");
        for request in [
            serde_json::json!({
                "id": "same-file", "command": "zoom", "file": &file,
                "symbols": ["publish", "Runtime.publish"],
            }),
            serde_json::json!({
                "id": "multi-target", "command": "zoom", "targets": [
                    {"file": &file, "symbols": "publish"},
                    {"file": &file, "symbols": "Runtime.publish"},
                ],
            }),
        ] {
            let response = handle_zoom(&serde_json::from_value(request).unwrap(), &ctx);
            let text = crate::subc_format::format_response("zoom", &response, false);
            assert!(
                text.starts_with("Incomplete zoom results: 1 of 2 symbols unresolved."),
                "{text}"
            );
            assert!(text.contains("- `Runtime.publish` — publish(receipt: string, rawPatch: string): string (lines 2-4)"), "{text}");
            assert!(text.contains("- `SnapshotStore.publish` — publish(receipt: string, rawPatch: string): string (lines 8-10)"), "{text}");
            assert!(
                !text.contains(":1-1 [ambiguous_symbol") && !text.contains("1: symbol"),
                "{text}"
            );
            assert!(text.contains("3:     return `runtime:"), "{text}");
            assert_eq!(response.data["complete"], false);
            let entries = response.data["symbols"]
                .as_array()
                .or_else(|| response.data["targets"].as_array())
                .unwrap();
            assert_eq!(entries[0]["response"]["success"], true);
            assert_eq!(
                entries[0]["response"]["candidates"][0]["qualified_name"],
                "Runtime.publish"
            );
        }
    }

    #[test]
    fn reply_quality_url_zoom_heading_miss_offers_a_working_heading() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/src/source.rs.html";
        let source = "# crate\\_name/\n\nsource.rs\n\n# crate\\_name/\n\nsecond section\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-miss", url, "source.rs", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        for truncated in [false, true] {
            std::fs::write(
                path.with_extension("meta.json"),
                serde_json::json!({
                    "url": url, "contentType": "text/markdown", "extension": ".md", "fetchedAt": 0,
                    "download_truncated": truncated, "downloaded_bytes": 64, "total_bytes": 128,
                })
                .to_string(),
            )
            .unwrap();
            let miss = ask("source.rs");
            assert!(!miss.success);
            let text = miss.data["message"].as_str().unwrap();
            assert!(
                text.contains("URL zoom looks up HTML/Markdown headings."),
                "{text}"
            );
            assert_eq!(text.contains("downloaded prefix"), truncated, "{text}");
            let selector = text
                .lines()
                .find_map(|line| {
                    line.strip_prefix("- ")?
                        .rsplit_once(" (lines ")
                        .map(|(selector, _)| selector)
                })
                .unwrap();
            assert_eq!(selector, "crate_name/#L1");
            let found = ask(selector);
            assert!(
                found.success && found.data["kind"] == "heading",
                "{found:?}"
            );
            assert!(found.data["content"]
                .as_str()
                .unwrap()
                .contains("source.rs"));
        }
    }

    #[test]
    fn zoom_read_manifest_tracks_reexports_and_masks_only_affected_results() {
        let root = tempfile::tempdir().unwrap();
        // Without a project root, a manifest names each file at its canonical
        // location, so build the fixture there.
        let dir = crate::path_identity::canonicalize_normalized(root.path());
        let barrel = dir.join("barrel.ts");
        let secret = dir.join("secret.ts");
        let allowed = dir.join("allowed.ts");
        std::fs::write(
            &barrel,
            "export { hidden } from './secret';\nexport function local() {}\n",
        )
        .unwrap();
        std::fs::write(
            &secret,
            "export function hidden() { return 'PRIVATE_BODY'; }\n",
        )
        .unwrap();
        std::fs::write(
            &allowed,
            "export function visible() { return 'PUBLIC_BODY'; }\n",
        )
        .unwrap();
        let mut req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "read-manifest", "command": "zoom", "callgraph": true,
            "targets": [
                { "file": barrel, "symbols": ["hidden"] },
                { "file": allowed, "symbols": ["visible"] },
            ],
        }))
        .unwrap();
        let ctx = make_ctx();
        let response = handle_zoom(&req, &ctx);
        assert!(response.success, "{:?}", response.data);
        let manifest = &response.data["targets"][0]["response"]["content_files"];
        let expected: BTreeSet<_> = [barrel.clone(), secret.clone()].into_iter().collect();
        assert_eq!(*manifest, serde_json::json!(expected));
        assert!(response.data["targets"][0]["response"]["content"]
            .as_str()
            .unwrap()
            .contains("PRIVATE_BODY"));

        let _plugin = crate::access_policy::plugin_call_for_test();
        req.params["_exclude_read_paths"] = serde_json::json!([secret]);
        let filtered = handle_zoom(&req, &ctx);
        let denied = &filtered.data["targets"][0]["response"];
        assert_eq!(denied["code"], "permission_denied");
        assert!(denied["message"].as_str().unwrap().contains("secret.ts"));
        assert!(denied.get("content").is_none());
        assert!(!filtered.data.to_string().contains("PRIVATE_BODY"));
        assert!(filtered.data["targets"][1]["response"]["content"]
            .as_str()
            .unwrap()
            .contains("PUBLIC_BODY"));
        assert_eq!(filtered.data["content_files"], serde_json::json!([allowed]));

        let mut direct =
            make_zoom_request("same-file", barrel.to_str().unwrap(), "hidden local", None);
        direct.params["_exclude_read_paths"] = serde_json::json!([secret]);
        let same_file = handle_zoom(&direct, &ctx);
        assert_eq!(same_file.data["complete"], false);
        assert_eq!(
            same_file.data["symbols"][0]["response"]["code"],
            "permission_denied"
        );
        assert_eq!(same_file.data["symbols"][1]["response"]["success"], true);
    }

    #[cfg(unix)]
    #[test]
    fn zoom_manifest_uses_symlinked_project_root_spelling_and_sorts_paths() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let real_root = temp.path().join("project");
        std::fs::create_dir(&real_root).unwrap();
        let request_root = temp.path().join("project-alias");
        symlink(&real_root, &request_root).unwrap();
        std::fs::write(
            &real_root.join("barrel.ts"),
            "export { hidden } from './secret';\n",
        )
        .unwrap();
        std::fs::write(
            &real_root.join("secret.ts"),
            "export function hidden() { return 'PRIVATE_BODY'; }\n",
        )
        .unwrap();
        // The manifest takes the spelling of the configured project root, not
        // of the request: an alias root (like macOS `/var` for `/private/var`)
        // keeps its alias, and a real root names the real files even when the
        // request goes through the alias.
        for configured_root in [&request_root, &real_root] {
            let ctx = crate::test_context(
                Box::new(TreeSitterProvider::new()),
                Config {
                    project_root: Some(configured_root.clone()),
                    file_access: aft_base::config::FileAccessConfig {
                        outside_project: aft_base::config::OutsideProject::Refuse,
                    },
                    ..Config::default()
                },
            );
            let request = serde_json::from_value(serde_json::json!({
                "id": "symlinked-read-manifest", "command": "zoom",
                "file": request_root.join("barrel.ts"), "symbol": "hidden",
            }))
            .unwrap();

            let response = handle_zoom(&request, &ctx);
            assert!(response.success, "{:?}", response.data);
            let manifest = response.data["content_files"].as_array().unwrap();
            let expected: Vec<_> = [
                configured_root.join("barrel.ts"),
                configured_root.join("secret.ts"),
            ]
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
            assert_eq!(response.data["content_files"], serde_json::json!(expected));
            assert!(manifest
                .windows(2)
                .all(|pair| pair[0].as_str().unwrap() < pair[1].as_str().unwrap()));
        }
    }

    /// Writes a barrel that re-exports `hidden` from a secret file and returns a
    /// context bound to `root`. Permission rules name files relative to the
    /// project root, so every manifest path must name the file it came from.
    #[cfg(unix)]
    fn symlinked_reexport_ctx(root: &Path) -> AppContext {
        crate::test_context(
            Box::new(TreeSitterProvider::new()),
            Config {
                project_root: Some(root.to_path_buf()),
                file_access: aft_base::config::FileAccessConfig {
                    outside_project: aft_base::config::OutsideProject::Refuse,
                },
                ..Config::default()
            },
        )
    }

    /// Zooms `requested`, then repeats the zoom with `secret` excluded the way
    /// a host does after a read-rule denial, and checks both manifests.
    #[cfg(unix)]
    fn assert_symlinked_reexport_manifest(
        ctx: &AppContext,
        requested: &Path,
        barrel: &Path,
        secret: &Path,
    ) {
        let mut request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "symlinked-reexport", "command": "zoom",
            "file": requested, "symbol": "hidden",
        }))
        .unwrap();
        let response = handle_zoom(&request, ctx);
        assert!(response.success, "{:?}", response.data);
        assert!(response.data.to_string().contains("PRIVATE_BODY"));
        let expected: BTreeSet<_> = [barrel.to_path_buf(), secret.to_path_buf()]
            .into_iter()
            .collect();
        assert_eq!(response.data["content_files"], serde_json::json!(expected));

        let _plugin = crate::access_policy::plugin_call_for_test();
        request.params["_exclude_read_paths"] = serde_json::json!([secret]);
        let filtered = serde_json::to_value(handle_zoom(&request, ctx)).unwrap();
        assert_eq!(filtered["code"], "permission_denied", "{filtered}");
        assert!(!filtered.to_string().contains("PRIVATE_BODY"));
    }

    #[cfg(unix)]
    #[test]
    fn zoom_manifest_names_reexport_source_through_deeper_symlink_at_real_location() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir(root.join("a")).unwrap();
        // `a/link` sits one directory deeper than the `src` directory it names.
        symlink(root.join("src"), root.join("a/link")).unwrap();
        std::fs::write(
            root.join("src/barrel.ts"),
            "export { hidden } from './secret';\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/secret.ts"),
            "export function hidden() { return 'PRIVATE_BODY'; }\n",
        )
        .unwrap();

        assert_symlinked_reexport_manifest(
            &symlinked_reexport_ctx(&root),
            &root.join("a/link/barrel.ts"),
            &root.join("src/barrel.ts"),
            &root.join("src/secret.ts"),
        );
    }

    #[cfg(unix)]
    #[test]
    fn zoom_manifest_names_reexport_source_through_upward_symlink_at_real_location() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        // `src/up` names the project root itself, so a request through it is
        // one directory deeper than the file it reads.
        symlink(&root, root.join("src/up")).unwrap();
        std::fs::write(
            root.join("barrel.ts"),
            "export { hidden } from './src/secret';\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/secret.ts"),
            "export function hidden() { return 'PRIVATE_BODY'; }\n",
        )
        .unwrap();

        assert_symlinked_reexport_manifest(
            &symlinked_reexport_ctx(&root),
            &root.join("src/up/barrel.ts"),
            &root.join("barrel.ts"),
            &root.join("src/secret.ts"),
        );
    }

    #[cfg(unix)]
    #[test]
    fn zoom_manifest_names_sources_outside_the_project_root_canonically() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let real = temp.path().join("outside");
        let alias = temp.path().join("outside-alias");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&real).unwrap();
        symlink(&real, &alias).unwrap();
        std::fs::write(
            real.join("barrel.ts"),
            "export { hidden } from './secret';\n",
        )
        .unwrap();
        std::fs::write(
            real.join("secret.ts"),
            "export function hidden() { return 'PRIVATE_BODY'; }\n",
        )
        .unwrap();
        let canonical = crate::path_identity::canonicalize_normalized(&real);

        // Neither a missing project root nor a root that does not contain the
        // sources may lend the request's alias spelling to the manifest.
        for project_root in [None, Some(project)] {
            let ctx = crate::test_context(
                Box::new(TreeSitterProvider::new()),
                Config {
                    project_root: project_root.clone(),
                    ..Config::default()
                },
            );
            let request = serde_json::from_value(serde_json::json!({
                "id": "outside-root-manifest", "command": "zoom",
                "file": alias.join("barrel.ts"), "symbol": "hidden",
            }))
            .unwrap();
            let response = handle_zoom(&request, &ctx);
            assert!(response.success, "{project_root:?}: {:?}", response.data);
            let expected: BTreeSet<_> = [canonical.join("barrel.ts"), canonical.join("secret.ts")]
                .into_iter()
                .collect();
            assert_eq!(
                response.data["content_files"],
                serde_json::json!(expected),
                "{project_root:?}"
            );
        }
    }

    #[test]
    fn indexed_coordinates_match_edit_offsets_for_large_mixed_line_endings() {
        let source = format!("{}\r\n多字\rsolo\nend\n", "é".repeat(20_000));
        let starts = zoom_line_starts(&source);
        for line in 0..8 {
            for col in [0, 1, 2, 20, 40_000, u32::MAX] {
                assert_eq!(
                    zoom_line_col_to_byte(&source, &starts, line, col),
                    line_col_to_byte(&source, line, col),
                    "line {line}, col {col}"
                );
            }
        }
    }

    #[test]
    fn parse_zoom_symbol_names_splits_whitespace_for_code() {
        let params = serde_json::json!({ "symbol": "InspectCategory active is_active" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Rust)).expect("parse");
        assert_eq!(names, vec!["InspectCategory", "active", "is_active"]);
    }

    #[test]
    fn parse_zoom_symbol_names_splits_top_level_commas_and_whitespace() {
        let params = serde_json::json!({ "symbols": "alpha, beta gamma, delta" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::TypeScript)).expect("parse");
        assert_eq!(names, vec!["alpha", "beta", "gamma", "delta"]);
    }

    #[test]
    fn parse_zoom_symbol_names_keeps_nested_signature_text_intact() {
        let params = serde_json::json!({
            "symbols": "alpha, runtime.publish(receipt, rawPatch) Generic<T, U>.apply(items: [First, Second], callback: (x: T, y: U) => void)"
        });
        let names = parse_zoom_symbol_names(&params, Some(LangId::TypeScript)).expect("parse");
        assert_eq!(
            names,
            vec![
                "alpha",
                "runtime.publish(receipt, rawPatch)",
                "Generic<T, U>.apply(items: [First, Second], callback: (x: T, y: U) => void)"
            ]
        );
    }

    #[test]
    fn parse_zoom_symbol_names_drops_context_from_a_pasted_menu_entry() {
        let params = serde_json::json!({
            "symbols": "- `Runtime.publish` — publish(receipt: string, rawPatch: string): string (lines 2-4)"
        });
        let names = parse_zoom_symbol_names(&params, Some(LangId::TypeScript)).expect("parse");
        assert_eq!(names, ["Runtime.publish"]);
    }

    #[test]
    fn parse_zoom_symbol_names_does_not_split_markdown_headings() {
        let params = serde_json::json!({ "symbols": "Getting Started" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Markdown)).expect("parse");
        assert_eq!(names, vec!["Getting Started"]);
    }

    #[test]
    fn parse_zoom_symbol_names_does_not_split_html_headings() {
        let params = serde_json::json!({ "symbol": "Last Heading" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Html)).expect("parse");
        assert_eq!(names, vec!["Last Heading"]);
    }

    #[test]
    fn parse_zoom_symbol_names_single_token_unchanged() {
        let params = serde_json::json!({ "symbol": "compute" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::TypeScript)).expect("parse");
        assert_eq!(names, vec!["compute"]);
    }

    #[test]
    fn parse_zoom_symbol_names_symbols_array_unchanged() {
        let params = serde_json::json!({ "symbols": ["A", "B", "C"] });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Rust)).expect("parse");
        assert_eq!(names, vec!["A", "B", "C"]);
    }

    #[test]
    fn parse_zoom_symbol_names_absorbs_stringified_array_for_headings() {
        // Models sometimes JSON-stringify the array form; headings keep spaces.
        let params =
            serde_json::json!({ "symbols": "[\"2. Identity material\", \"3. Enrollment\"]" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Markdown)).expect("parse");
        assert_eq!(names, vec!["2. Identity material", "3. Enrollment"]);
    }

    #[test]
    fn parse_zoom_symbol_names_absorbs_stringified_array_for_code() {
        let params = serde_json::json!({ "symbol": "[\"alpha\", \"beta\"]" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Rust)).expect("parse");
        assert_eq!(names, vec!["alpha", "beta"]);
    }

    #[test]
    fn parse_zoom_symbol_names_bracketed_heading_not_misparsed() {
        // A real heading that starts with '[' but is not a JSON array must
        // stay a single lookup name.
        let params = serde_json::json!({ "symbols": "[Draft] Rollout plan" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Markdown)).expect("parse");
        assert_eq!(names, vec!["[Draft] Rollout plan"]);
    }

    #[test]
    fn parse_zoom_symbol_names_non_string_json_array_not_absorbed() {
        // "[1, 2]" parses as JSON but not as symbol names; fall through to
        // ordinary handling rather than returning numbers-as-names.
        let params = serde_json::json!({ "symbols": "[1, 2]" });
        let names = parse_zoom_symbol_names(&params, Some(LangId::Rust)).expect("parse");
        assert_eq!(names, vec!["[1, 2]"]);
    }

    // --- Call extraction tests ---

    #[test]
    fn extract_calls_finds_direct_calls() {
        let source = std::fs::read_to_string(fixture_path("calls.ts")).unwrap();
        let mut parser = FileParser::new();
        let path = fixture_path("calls.ts");
        let (tree, lang) = parser.parse(&path).unwrap();

        // `compute` calls `helper` — find compute's range from symbols
        let ctx = make_ctx();
        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let compute = symbols.iter().find(|s| s.name == "compute").unwrap();

        let byte_start =
            line_col_to_byte(&source, compute.range.start_line, compute.range.start_col);
        let byte_end = line_col_to_byte(&source, compute.range.end_line, compute.range.end_col);

        let calls = extract_calls_in_range(&source, tree.root_node(), byte_start, byte_end, lang);
        let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();

        assert!(
            names.contains(&"helper"),
            "compute should call helper, got: {:?}",
            names
        );
    }

    #[test]
    fn extract_calls_finds_member_calls() {
        let source = std::fs::read_to_string(fixture_path("calls.ts")).unwrap();
        let mut parser = FileParser::new();
        let path = fixture_path("calls.ts");
        let (tree, lang) = parser.parse(&path).unwrap();

        let ctx = make_ctx();
        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let run_all = symbols.iter().find(|s| s.name == "runAll").unwrap();

        let byte_start =
            line_col_to_byte(&source, run_all.range.start_line, run_all.range.start_col);
        let byte_end = line_col_to_byte(&source, run_all.range.end_line, run_all.range.end_col);

        let calls = extract_calls_in_range(&source, tree.root_node(), byte_start, byte_end, lang);
        let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();

        assert!(
            names.contains(&"add"),
            "runAll should call this.add, got: {:?}",
            names
        );
        assert!(
            names.contains(&"helper"),
            "runAll should call helper, got: {:?}",
            names
        );
    }

    #[test]
    fn extract_calls_unused_function_has_no_calls() {
        let source = std::fs::read_to_string(fixture_path("calls.ts")).unwrap();
        let mut parser = FileParser::new();
        let path = fixture_path("calls.ts");
        let (tree, lang) = parser.parse(&path).unwrap();

        let ctx = make_ctx();
        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let unused = symbols.iter().find(|s| s.name == "unused").unwrap();

        let byte_start = line_col_to_byte(&source, unused.range.start_line, unused.range.start_col);
        let byte_end = line_col_to_byte(&source, unused.range.end_line, unused.range.end_col);

        let calls = extract_calls_in_range(&source, tree.root_node(), byte_start, byte_end, lang);
        // console.log is the only call, but "log" or "console" aren't known symbols
        let known_names = [
            "helper",
            "compute",
            "orchestrate",
            "unused",
            "format",
            "display",
        ];
        let filtered: Vec<&str> = calls
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| known_names.contains(n))
            .collect();
        assert!(
            filtered.is_empty(),
            "unused should not call known symbols, got: {:?}",
            filtered
        );
    }

    // --- Context line tests ---

    #[test]
    fn context_lines_clamp_at_file_start() {
        // helper() is at the top of the file (line 2) — context_before should be clamped
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let helper = symbols.iter().find(|s| s.name == "helper").unwrap();

        let source = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = source.lines().collect();
        let start = helper.range.start_line as usize;

        // With context_lines=5, ctx_start should clamp to 0
        let ctx_start = start.saturating_sub(5);
        let context_before: Vec<&str> = lines[ctx_start..start].to_vec();
        // Should have at most `start` lines (not panic)
        assert!(context_before.len() <= start);
    }

    #[test]
    fn context_lines_clamp_at_file_end() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let display = symbols.iter().find(|s| s.name == "display").unwrap();

        let source = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = source.lines().collect();
        let end = display.range.end_line as usize;

        // With context_lines=20, should clamp to file length
        let ctx_end = (end + 1 + 20).min(lines.len());
        let context_after: Vec<&str> = if end + 1 < lines.len() {
            lines[(end + 1)..ctx_end].to_vec()
        } else {
            vec![]
        };
        // Should not panic regardless of context_lines size
        assert!(context_after.len() <= 20);
    }

    // --- Body extraction test ---

    #[test]
    fn body_extraction_matches_source() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let compute = symbols.iter().find(|s| s.name == "compute").unwrap();

        let source = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = source.lines().collect();
        let start = compute.range.start_line as usize;
        let end = compute.range.end_line as usize;
        let body = lines[start..=end].join("\n");

        assert!(
            body.contains("function compute"),
            "body should contain function declaration"
        );
        assert!(
            body.contains("helper(a)"),
            "body should contain call to helper"
        );
        assert!(
            body.contains("doubled + b"),
            "body should contain return expression"
        );
    }

    // --- Full zoom response tests ---

    #[test]
    fn body_range_expands_signature_range_to_include_body_calls() {
        let source = r#"function compute(
  value: number,
): number {
  return helper(value);
}

function helper(value: number): number {
  return value * 2;
}
"#;
        let grammar = crate::parser::grammar_for(LangId::TypeScript).unwrap();
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar).unwrap();
        let tree = parser.parse(source, None).unwrap();
        let signature_end = source.find('{').expect("function has body");

        let (body_start, body_end) =
            symbol_body_byte_range(tree.root_node(), 0, signature_end).expect("body range");
        let calls = extract_calls_in_range(
            source,
            tree.root_node(),
            body_start,
            body_end,
            LangId::TypeScript,
        );
        let names = calls
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();

        assert!(
            names.contains(&"helper"),
            "call inside the function body should be included: {names:?}"
        );
    }

    #[test]
    fn indexed_offsets_avoid_repeated_prefix_scans_at_end_of_large_file() {
        let source = format!("{}last é\r\n", "line\n".repeat(20_000));
        ZOOM_COORD_BYTES_SCANNED.with(|count| count.set(0));
        let starts = zoom_line_starts(&source);
        let mut old_prefix_bytes = 0;
        for _ in 0..80 {
            let scanned = source
                .split_inclusive('\n')
                .take(20_001)
                .map(str::len)
                .sum::<usize>();
            old_prefix_bytes += scanned;
            assert_eq!(
                zoom_line_col_to_byte(&source, &starts, 20_000, 5),
                line_col_to_byte(&source, 20_000, 5)
            );
        }
        let indexed_bytes = ZOOM_COORD_BYTES_SCANNED.with(|count| count.get());
        assert!(old_prefix_bytes > indexed_bytes * 70);
        eprintln!("coordinate prefix bytes: baseline {old_prefix_bytes}, indexed {indexed_bytes}");
    }

    #[test]
    fn zoom_enrichment_reuses_source_bytes_and_matches_legacy_output() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        ctx.provider().list_symbols(&path).unwrap();
        let req = make_zoom_request_cg("source", path.to_str().unwrap(), "compute");
        let reads = || crate::parser::work_counters::FILE_PARSE_READS.with(|count| count.get());
        LEGACY_ZOOM_PARSE.with(|legacy| legacy.set(true));
        let before = reads();
        let reference = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        assert_eq!(reads() - before, 1);
        LEGACY_ZOOM_PARSE.with(|legacy| legacy.set(false));
        let before = reads();
        let actual = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        assert_eq!(actual, reference);
        assert_eq!(actual["success"], true);
        assert_eq!(
            reads() - before,
            0,
            "enrichment must parse the already-read source"
        );
    }

    #[test]
    fn batch_callgraph_reuses_file_enrichment_and_matches_individual_zoom() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many.ts");
        let source = format!(
            "{}{}",
            "// filler\n".repeat(20_000),
            (0..80)
                .map(|i| format!("function f{i}() {{ f0(); }}\n"))
                .collect::<String>()
        );
        std::fs::write(&path, &source).unwrap();
        let names = (1..40).map(|i| format!("f{i}")).collect::<Vec<_>>();
        let req = make_zoom_request_cg("many", path.to_str().unwrap(), "f1");
        ZOOM_INDEXED_OFFSET_LOOKUPS.with(|count| count.set(0));
        ZOOM_CALL_NAME_COMPARISONS.with(|count| count.set(0));
        ZOOM_ENRICHMENT_BUILDS.with(|count| count.set(0));
        let mut analysis = ZoomAnalysisMemo::default();
        let mut shared_responses = Vec::new();
        for name in &names {
            let shared = zoom_one_symbol(
                &req,
                &ctx,
                &path,
                path.to_str().unwrap(),
                &ZoomSource::new(&source),
                name,
                0,
                true,
                &mut analysis,
            );
            shared_responses.push(serde_json::to_value(shared).unwrap());
        }
        assert_eq!(analysis.enrichments.len(), 1);
        assert_eq!(ZOOM_ENRICHMENT_BUILDS.with(|count| count.get()), 1);
        let actual_comparisons = ZOOM_CALL_NAME_COMPARISONS.with(|count| count.get());
        let enriched = &analysis.enrichments[&path];
        let baseline_comparisons = enriched.symbols.len() * enriched.calls.len() * names.len();
        assert!(baseline_comparisons > actual_comparisons * 20);
        eprintln!("zoom incoming call comparisons: baseline {baseline_comparisons}, indexed {actual_comparisons}");
        eprintln!(
            "batch parses/extractions: baseline {}, shared {}",
            names.len(),
            analysis.enrichments.len()
        );
        for (name, shared) in names.iter().zip(shared_responses) {
            let standalone = zoom_one_symbol(
                &req,
                &ctx,
                &path,
                path.to_str().unwrap(),
                &ZoomSource::new(&source),
                name,
                0,
                true,
                &mut ZoomAnalysisMemo::default(),
            );
            assert_eq!(shared, serde_json::to_value(standalone).unwrap());
        }
        assert_eq!(
            ZOOM_ENRICHMENT_BUILDS.with(|count| count.get()),
            names.len() + 1
        );
        assert!(ZOOM_INDEXED_OFFSET_LOOKUPS.with(|count| count.get()) > names.len());
    }

    /// Several targets in one file share one read and one call enrichment,
    /// and answer exactly as separate zooms would.
    #[test]
    fn multi_target_zoom_reads_and_enriches_each_file_once() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let file = path.to_str().unwrap();
        let names = ["helper", "compute", "orchestrate"];
        let targets: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({ "file": file, "symbol": name }))
            .collect();
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "targets",
            "command": "zoom",
            "targets": targets,
            "callgraph": true,
        }))
        .unwrap();
        ZOOM_FILE_READS.with(|count| count.set(0));
        ZOOM_ENRICHMENT_BUILDS.with(|count| count.set(0));
        let batch = serde_json::to_value(handle_zoom(&request, &ctx)).unwrap();
        assert_eq!(ZOOM_FILE_READS.with(|count| count.get()), 1);
        assert_eq!(ZOOM_ENRICHMENT_BUILDS.with(|count| count.get()), 1);

        let entries = batch["targets"].as_array().expect("targets");
        assert_eq!(entries.len(), names.len());
        for (entry, name) in entries.iter().zip(names) {
            let alone = zoom_one_target_response(
                &request,
                &ctx,
                file,
                name,
                3,
                true,
                &mut ZoomTargetMemo::default(),
            );
            let single = serialize_zoom_target_response(&request, alone);
            assert_eq!(entry["response"], single, "{name}");
            assert_eq!(single["success"], true, "{name}: {single}");
        }
    }

    #[test]
    fn zoom_leaf_returns_full_body_without_budget_marker() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let req = make_zoom_request(
            "z-leaf-full",
            path.to_str().unwrap(),
            "repeatedOutgoing",
            None,
        );
        let resp = handle_zoom(&req, &ctx);
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true, "zoom should succeed: {json:?}");

        let symbols = ctx.provider().list_symbols(&path).unwrap();
        let target = symbols
            .iter()
            .find(|symbol| symbol.name == "repeatedOutgoing")
            .unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        let lines = source.lines().collect::<Vec<_>>();
        let expected =
            lines[target.range.start_line as usize..=target.range.end_line as usize].join("\n");

        assert_eq!(json["content"].as_str().unwrap(), expected);
        assert!(
            !json["content"]
                .as_str()
                .unwrap()
                .contains("more lines — zoom"),
            "explicit zoom must not budget-cap leaf bodies"
        );
    }

    #[test]
    fn zoom_callgraph_nested_doc_commented_function_keeps_own_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested.ts");
        std::fs::write(
            &path,
            r#"function outer() {
  before();
  /** Acquire the background lease. */
  function A() {
    acquireRefreshFileLock();
  }
  after();
  A();
}
import { before, acquireRefreshFileLock, after } from './ops';
"#,
        )
        .unwrap();
        let ctx = make_ctx();
        for (name, expected) in [
            (
                "A",
                serde_json::json!([{ "name": "acquireRefreshFileLock", "line": 5 }]),
            ),
            (
                "outer",
                serde_json::json!([
                    { "name": "before", "line": 2 },
                    { "name": "acquireRefreshFileLock", "line": 5 },
                    { "name": "after", "line": 7 },
                    { "name": "A", "line": 8 },
                ]),
            ),
        ] {
            let req = make_zoom_request_cg(name, path.to_str().unwrap(), name);
            let json = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
            assert_eq!(json["success"], true, "{json}");
            assert_eq!(json["annotations"]["calls_out"], expected, "{name}");
        }
    }

    #[test]
    fn zoom_incoming_call_range_index_matches_nested_legacy_attribution() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fan_in.ts");
        let source = format!(
            "{}{}",
            "function target(arg?: unknown) { target(); }\n\
             function outer() {\n\
               function inner() {\n\
                 target(target());\n\
                 target();\n\
               }\n\
               target();\n\
             }\n",
            (0..512)
                .map(|i| format!("function fan{i}() {{ target(); }}\n"))
                .collect::<String>()
        );
        std::fs::write(&path, &source).unwrap();
        let file = path.to_str().unwrap();
        let req = make_zoom_request_cg("range-index", file, "target");
        let ctx = make_ctx();
        let mut analysis = ZoomAnalysisMemo::default();
        ZOOM_CALL_NAME_COMPARISONS.with(|count| count.set(0));
        let actual = zoom_one_symbol(
            &req,
            &ctx,
            &path,
            file,
            &ZoomSource::new(&source),
            "target",
            0,
            true,
            &mut analysis,
        );
        assert!(actual.success, "{:?}", actual.data);
        let enrichment = &analysis.enrichments[&path];
        let target = enrichment
            .symbols
            .iter()
            .find(|s| s.name == "target")
            .unwrap();
        let matching: Vec<_> = enrichment
            .calls
            .iter()
            .filter(|c| c.name == "target")
            .collect();
        let mut reference = Vec::new();
        for sym in enrichment.symbols.iter() {
            if sym.name == target.name && sym.range.start_line == target.range.start_line {
                continue;
            }
            let start = line_col_to_byte(&source, sym.range.start_line, sym.range.start_col);
            let end = line_col_to_byte(&source, sym.range.end_line, sym.range.end_col);
            for call in &matching {
                if call.start_byte >= start && call.end_byte <= end {
                    reference.push(CallRef {
                        name: sym.name.clone(),
                        line: call.line,
                        extra_count: 0,
                    });
                }
            }
        }
        let reference = dedupe_call_refs_by_name(reference);
        let nested = |name| reference.iter().find(|call| call.name == name).unwrap();
        assert_eq!((nested("outer").line, nested("outer").extra_count), (4, 3));
        assert_eq!((nested("inner").line, nested("inner").extra_count), (4, 2));
        assert_eq!(reference.len(), 514);
        assert_eq!(
            serde_json::to_vec(&actual.data["annotations"]["called_by"]).unwrap(),
            serde_json::to_vec(&serde_json::to_value(&reference).unwrap()).unwrap(),
        );
        let old_work = (enrichment.symbols.len() - 1) * matching.len();
        let indexed_work = ZOOM_CALL_NAME_COMPARISONS.with(|count| count.get());
        assert!(indexed_work * 20 < old_work, "{indexed_work} vs {old_work}");
    }

    #[test]
    fn zoom_callgraph_doc_commented_exports_keep_own_calls() {
        assert_adjacent_zoom_calls(
            "ts",
            r#"import { acquireRefreshFileLock } from './lock';

/**
 * Acquire the background lease.
 */
export function A() {
  items.map(String);
  JSON.stringify(items);
  return acquireRefreshFileLock();
}

export function B() {
  A();
  claimBackgroundRefresh();
  runUnderBackgroundLease();
  runUnderBackgroundLease();
}

function claimBackgroundRefresh() {}
function runUnderBackgroundLease() {}
"#,
            serde_json::json!([{ "name": "acquireRefreshFileLock", "line": 9 }]),
            serde_json::json!([
                { "name": "A", "line": 13 },
                { "name": "claimBackgroundRefresh", "line": 14 },
                { "name": "runUnderBackgroundLease", "line": 15, "extra_count": 1 },
            ]),
            13,
        );
    }

    #[test]
    fn zoom_callgraph_rust_doc_commented_functions_keep_own_calls() {
        assert_adjacent_zoom_calls(
            "rs",
            r#"use crate::lock::acquire_refresh_file_lock;

/// Acquire the background lease.
#[inline]
pub fn A() {
    vec.push(1);
    text.trim();
    acquire_refresh_file_lock();
}

pub fn B() {
    A();
    claim_background_refresh();
    run_under_background_lease();
    run_under_background_lease();
}

fn claim_background_refresh() {}
fn run_under_background_lease() {}
"#,
            serde_json::json!([{ "name": "acquire_refresh_file_lock", "line": 8 }]),
            serde_json::json!([
                { "name": "A", "line": 12 },
                { "name": "claim_background_refresh", "line": 13 },
                { "name": "run_under_background_lease", "line": 14, "extra_count": 1 },
            ]),
            12,
        );
    }

    #[test]
    fn zoom_callgraph_python_decorated_functions_keep_own_calls() {
        assert_adjacent_zoom_calls(
            "py",
            r#"from lock import acquire_refresh_file_lock

@lease
def A():
    "Acquire the background lease."
    len(items)
    print(items)
    return acquire_refresh_file_lock()

def B():
    A()
    claim_background_refresh()
    run_under_background_lease()
    run_under_background_lease()

def claim_background_refresh():
    pass

def run_under_background_lease():
    pass
"#,
            serde_json::json!([{ "name": "acquire_refresh_file_lock", "line": 8 }]),
            serde_json::json!([
                { "name": "A", "line": 11 },
                { "name": "claim_background_refresh", "line": 12 },
                { "name": "run_under_background_lease", "line": 13, "extra_count": 1 },
            ]),
            11,
        );
    }

    fn assert_adjacent_zoom_calls(
        extension: &str,
        source: &str,
        a_calls: serde_json::Value,
        b_calls: serde_json::Value,
        a_call_line: u32,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("adjacent.{extension}"));
        std::fs::write(&path, source).unwrap();
        let ctx = make_ctx();
        for (name, expected) in [("A", a_calls), ("B", b_calls)] {
            let req = make_zoom_request_cg(name, path.to_str().unwrap(), name);
            let json = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
            assert_eq!(json["success"], true, "{json}");
            assert_eq!(
                json["annotations"]["calls_out"], expected,
                "{extension}:{name}"
            );
            for call in json["annotations"]["calls_out"].as_array().unwrap() {
                let line = call["line"].as_u64().unwrap();
                assert!(line > json["range"]["start_line"].as_u64().unwrap());
                assert!(line <= json["range"]["end_line"].as_u64().unwrap() + 1);
            }
            if name == "A" {
                assert_eq!(json["annotations"]["other_calls"], 2);
                assert_eq!(
                    json["annotations"]["called_by"],
                    serde_json::json!([{ "name": "B", "line": a_call_line }]),
                );
                assert!(!json["content"].as_str().unwrap().contains("function B"));
                assert!(!json["content"].as_str().unwrap().contains("fn B"));
                assert!(!json["content"].as_str().unwrap().contains("def B"));
            } else {
                assert!(json["annotations"].get("other_calls").is_none());
            }
        }
    }

    #[test]
    fn zoom_callgraph_import_bindings_filter_noise_typescript() {
        assert_filtered_zoom_calls(
            "ts",
            r#"import { acquire as lock } from './lock';
import reader from './reader';
import * as fs from 'node:fs';
import type { TypeOnly } from './types';
function A() {
  lock();
  reader();
  fs.readFile();
  fs?.stat?.();
  reader().trim();
  ordinary.readFile();
  Math.random();
  items.map(String);
  TypeOnly();
  A();
  local();
}
function local() {}
"#,
            serde_json::json!([
                { "name": "lock", "line": 6 },
                { "name": "reader", "line": 7, "extra_count": 1 },
                { "name": "readFile", "line": 8 },
                { "name": "stat", "line": 9 },
                { "name": "A", "line": 15 },
                { "name": "local", "line": 16 },
            ]),
            5,
        );
    }

    #[test]
    fn zoom_callgraph_import_bindings_filter_noise_rust() {
        assert_filtered_zoom_calls(
            "rs",
            r#"use crate::lock::{acquire as lock, nested::{self as locks, renew as again}};
pub fn A() {
    lock();
    locks::acquire();
    again();
    locks::acquire().trim();
    vec.push(1);
    text.trim();
    A();
    local();
}
fn local() {}
"#,
            serde_json::json!([
                { "name": "lock", "line": 3 },
                { "name": "locks::acquire", "line": 4, "extra_count": 1 },
                { "name": "again", "line": 5 },
                { "name": "A", "line": 9 },
                { "name": "local", "line": 10 },
            ]),
            3,
        );
    }

    #[test]
    fn zoom_callgraph_import_bindings_filter_noise_python() {
        assert_filtered_zoom_calls(
            "py",
            r#"from locks import acquire as lock
import os.path, json as codec
def A():
    lock()
    os.path.exists('x')
    codec.dumps([])
    codec.dumps([]).strip()
    ordinary.dumps([])
    len([])
    print('x')
    A()
    local()
def local():
    pass
"#,
            serde_json::json!([
                { "name": "lock", "line": 4 },
                { "name": "exists", "line": 5 },
                { "name": "dumps", "line": 6, "extra_count": 1 },
                { "name": "A", "line": 11 },
                { "name": "local", "line": 12 },
            ]),
            4,
        );
    }

    fn assert_filtered_zoom_calls(
        extension: &str,
        source: &str,
        expected: serde_json::Value,
        other_calls: u32,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("bindings.{extension}"));
        std::fs::write(&path, source).unwrap();
        let ctx = make_ctx();
        let req = make_zoom_request_cg("bindings", path.to_str().unwrap(), "A");
        let json = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        assert_eq!(json["success"], true, "{json}");
        assert_eq!(json["annotations"]["calls_out"], expected, "{extension}");
        assert_eq!(
            json["annotations"]["other_calls"], other_calls,
            "{extension}"
        );
    }

    #[test]
    fn zoom_response_has_calls_out_and_called_by() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");

        let req = make_zoom_request_cg("z-1", path.to_str().unwrap(), "compute");
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true, "zoom should succeed: {:?}", json);
        // No index-store checkout is bound here: the file-local call lists
        // below are still returned, alongside an explicit callgraph status.
        assert_eq!(json["callgraph"]["status"], "unavailable");
        assert_eq!(json["callgraph"]["code"], "callgraph_unavailable");
        assert_eq!(
            json["callgraph"]["index"],
            serde_json::json!({"status": "off", "reason": "not_bound"})
        );

        let calls_out = json["annotations"]["calls_out"]
            .as_array()
            .expect("calls_out array");
        let out_names: Vec<&str> = calls_out
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(
            out_names.contains(&"helper"),
            "compute calls helper: {:?}",
            out_names
        );

        let called_by = json["annotations"]["called_by"]
            .as_array()
            .expect("called_by array");
        let by_names: Vec<&str> = called_by
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(
            by_names.contains(&"orchestrate"),
            "orchestrate calls compute: {:?}",
            by_names
        );
    }

    #[test]
    fn zoom_callgraph_dedupes_repeated_call_sites_by_name() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");

        let req = make_zoom_request_cg("z-dedupe-out", path.to_str().unwrap(), "repeatedOutgoing");
        let resp = handle_zoom(&req, &ctx);
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true, "zoom should succeed: {json:?}");

        let calls_out = json["annotations"]["calls_out"]
            .as_array()
            .expect("calls_out array");
        let helper_refs = calls_out
            .iter()
            .filter(|call| call["name"] == "helper")
            .collect::<Vec<_>>();
        assert_eq!(
            helper_refs.len(),
            1,
            "helper should be folded once: {calls_out:?}"
        );
        assert_eq!(helper_refs[0]["extra_count"], 1);
        assert!(
            calls_out.iter().any(|call| call["name"] == "format"),
            "distinct callee must not be folded into helper: {calls_out:?}"
        );

        let req = make_zoom_request_cg("z-dedupe-by", path.to_str().unwrap(), "compute");
        let resp = handle_zoom(&req, &ctx);
        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true, "zoom should succeed: {json:?}");

        let called_by = json["annotations"]["called_by"]
            .as_array()
            .expect("called_by array");
        let repeat_refs = called_by
            .iter()
            .filter(|call| call["name"] == "repeatCompute")
            .collect::<Vec<_>>();
        assert_eq!(
            repeat_refs.len(),
            1,
            "repeatCompute should be folded once: {called_by:?}"
        );
        assert_eq!(repeat_refs[0]["extra_count"], 1);
        assert!(
            called_by.iter().any(|call| call["name"] == "orchestrate"),
            "distinct caller must not be folded into repeatCompute: {called_by:?}"
        );
    }

    #[test]
    fn zoom_response_empty_annotations_for_unused() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");

        let req = make_zoom_request_cg("z-2", path.to_str().unwrap(), "unused");
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true);

        let _calls_out = json["annotations"]["calls_out"].as_array().unwrap();
        let called_by = json["annotations"]["called_by"].as_array().unwrap();

        // calls_out exists (may contain console.log but no known symbols)
        // called_by should be empty — nobody calls unused
        assert!(
            called_by.is_empty(),
            "unused should not be called by anyone: {:?}",
            called_by
        );
    }

    #[test]
    fn zoom_default_omits_callgraph_annotations() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");

        let req = make_zoom_request("z-1-default", path.to_str().unwrap(), "compute", None);
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true, "zoom should succeed: {:?}", json);

        let calls_out = json["annotations"]["calls_out"]
            .as_array()
            .expect("calls_out array");
        let called_by = json["annotations"]["called_by"]
            .as_array()
            .expect("called_by array");
        assert!(
            calls_out.is_empty(),
            "default zoom should omit calls_out: {:?}",
            calls_out
        );
        assert!(
            called_by.is_empty(),
            "default zoom should omit called_by: {:?}",
            called_by
        );
    }

    #[test]
    fn zoom_symbol_not_found() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");

        let req = make_zoom_request("z-3", path.to_str().unwrap(), "nonexistent", None);
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], false);
        assert_eq!(json["code"], "symbol_not_found");
    }

    #[test]
    fn zoom_custom_context_lines() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");

        let req = make_zoom_request("z-4", path.to_str().unwrap(), "compute", Some(1));
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], true);

        let ctx_before = json["context_before"].as_array().unwrap();
        let ctx_after = json["context_after"].as_array().unwrap();
        // With context_lines=1, we get at most 1 line before and after
        assert!(
            ctx_before.len() <= 1,
            "context_before should be ≤1: {:?}",
            ctx_before
        );
        assert!(
            ctx_after.len() <= 1,
            "context_after should be ≤1: {:?}",
            ctx_after
        );
    }

    #[test]
    fn zoom_missing_file_param() {
        let ctx = make_ctx();
        let req = make_raw_request("z-5", r#"{"id":"z-5","command":"zoom","symbol":"foo"}"#);
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], false);
        assert_eq!(json["code"], "invalid_request");
    }

    #[test]
    fn zoom_missing_symbol_param() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        // Build the JSON via serde_json so Windows paths (with backslashes)
        // are escaped correctly. Hand-formatted JSON would treat `C:\path`
        // backslashes as escape sequences and fail to parse.
        let req_value = serde_json::json!({
            "id": "z-6",
            "command": "zoom",
            "file": path.to_string_lossy(),
        });
        let req_str = req_value.to_string();
        let req: RawRequest = serde_json::from_str(&req_str).unwrap();
        let resp = handle_zoom(&req, &ctx);

        let json = serde_json::to_value(&resp).unwrap();
        assert_eq!(json["success"], false);
        assert_eq!(json["code"], "invalid_request");
        let message = json["message"].as_str().unwrap();
        assert!(message.contains("Provide `batch: [{ target, symbols }]`"));
        assert!(!message.contains("`file`"));
    }

    #[test]
    fn test_suggest_close_symbols_unit() {
        let available = vec![
            "handle_grep_search".to_string(),
            "handle_semantic_search".to_string(),
            "handle_semantic_or_hybrid_search".to_string(),
            "compute_total".to_string(),
            "search".to_string(),
            "handle_search".to_string(),
        ];
        let original_available = available.clone();

        let suggestions = suggest_close_symbols("handle_search", &available, 5);
        assert_eq!(
            available, original_available,
            "nearest-name matching must not mutate the file outline candidates"
        );
        assert!(suggestions.contains(&"handle_grep_search".to_string()));
        assert!(suggestions.contains(&"handle_semantic_search".to_string()));
        assert!(suggestions.contains(&"handle_semantic_or_hybrid_search".to_string()));
        assert!(suggestions.contains(&"search".to_string()));
        assert!(!suggestions.contains(&"compute_total".to_string()));

        let suggestions_caps = suggest_close_symbols("HANDLE_SEARCH", &available, 5);
        assert_eq!(suggestions, suggestions_caps);

        let available2 = vec![
            "total".to_string(),
            "compute_total".to_string(),
            "unrelated".to_string(),
        ];
        let suggestions2 = suggest_close_symbols("totol", &available2, 5);
        assert_eq!(suggestions2, vec!["total".to_string()]);
    }

    #[test]
    fn zoom_symbol_miss_steers_to_ranged_outline_names() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let req = make_zoom_request("steer-symbol", path.to_str().unwrap(), "comput", None);

        let response = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        let message = response["message"].as_str().unwrap();
        assert_eq!(response["code"], "symbol_not_found");
        assert!(message.contains(RETRY_UNCHANGED_ZOOM_MESSAGE));
        assert!(message.contains("Choose one of these names from the file outline"));
        assert!(message.contains("`compute` (lines"));
    }

    #[test]
    fn zoom_symbol_miss_steers_when_the_file_is_likely_wrong() {
        let ctx = make_ctx();
        let path = fixture_path("calls.ts");
        let req = make_zoom_request(
            "steer-wrong-file",
            path.to_str().unwrap(),
            "entirely_unrelated_lookup",
            None,
        );

        let response = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        let message = response["message"].as_str().unwrap();
        assert_eq!(response["code"], "symbol_not_found");
        assert!(message.contains(RETRY_UNCHANGED_ZOOM_MESSAGE));
        assert!(message.contains("This file has"));
        assert!(message.contains("closest is `"));
        assert!(message.contains("may be in another file"));
        assert!(message.contains("change `target` or `symbols`"));
    }

    #[test]
    fn zoom_markdown_heading_miss_steers_to_ranged_headings() {
        assert_heading_miss_steering("zoom_steering.md");
    }

    #[test]
    fn zoom_html_heading_miss_steers_to_ranged_headings() {
        assert_heading_miss_steering("zoom_steering.html");
    }

    #[test]
    fn visible_heading_label_keeps_code_spans_as_written() {
        for (heading, visible) in [
            (r"Matching `\(` and \(x\)", r"Matching `\(` and (x)"),
            (r"`[a](b)` in [the docs](u)", r"`[a](b)` in the docs"),
            (r"[`f\(x\)`](u) returns", r"`f\(x\)` returns"),
            (r"[use `]` here](u)", r"use `]` here"),
            // A span that starts in the label and ends after it wins over the link.
            (r"[a ` b](u` c)", r"[a ` b](u` c)"),
            (r"``a ` \* b`` \*", r"``a ` \* b`` *"),
            // An escaped or unclosed backtick opens no span.
            (r"\`\(\` [x](u)", "`(` x"),
            (r"one ` \( [x](u)", "one ` ( x"),
        ] {
            assert_eq!(visible_heading_label(heading), visible, "{heading}");
        }
    }

    #[test]
    fn zoom_local_markdown_heading_matches_visible_section_labels() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sections.md");
        std::fs::write(
            &path,
            "## 3\\. Client Identifier\n\nfirst body\n\n\
             ## 4\\. Repeated\n\nsecond body\n\n\
             ## 5. Repeated\n\nthird body\n\n\
             ## 6\\. Path\\name\n\nlast body\n",
        )
        .unwrap();
        let file = path.to_str().unwrap();
        let ask = |name| handle_zoom(&make_zoom_request("local-heading", file, name, None), &ctx);

        for (label, body) in [
            ("Client Identifier", "first body"),
            ("3. Client Identifier", "first body"),
            ("4. Repeated", "second body"),
            ("5. Repeated", "third body"),
            (r"Path\name", "last body"),
        ] {
            let response = ask(label);
            assert_eq!(response.data["kind"], "heading", "{label}: {response:?}");
            assert!(response.data["content"].as_str().unwrap().contains(body));
        }
        let response = ask("Repeated");
        assert_eq!(response.data["kind"], "ambiguous_symbol", "{response:?}");
        assert_eq!(response.data["candidates"].as_array().unwrap().len(), 2);
        assert_eq!(ask("Pathname").data["code"], "symbol_not_found");
    }

    #[test]
    fn zoom_heading_plain_text_matches_trailing_explicit_id() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/docs";
        let source = "# What Nuance Live is [#what-it-is]\n\nintro\n\n## FAQ [#faq]\n\nfaq body\n\n## Guide {#guide}\n\nguide body\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-explicit-id", url, "FAQ", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        for plain in ["FAQ", "What Nuance Live is", "Guide"] {
            let found = ask(plain);
            assert!(found.success, "{plain}: {found:?}");
            assert_eq!(found.data["kind"], "heading", "{plain}");
        }
        for anchor in ["#faq", "#what-it-is", "#guide"] {
            let found = ask(anchor);
            assert!(found.success, "{anchor}: {found:?}");
            assert_eq!(found.data["kind"], "heading", "{anchor}");
        }
        for full in [
            "FAQ [#faq]",
            "What Nuance Live is [#what-it-is]",
            "Guide {#guide}",
        ] {
            let found = ask(full);
            assert!(found.success, "{full}: {found:?}");
        }

        // The outline keeps the raw names with their explicit ids.
        let names: Vec<String> = ctx
            .provider()
            .list_symbols(&path)
            .unwrap()
            .iter()
            .map(|symbol| symbol.name.clone())
            .collect();
        assert!(names.contains(&"FAQ [#faq]".to_string()), "{names:?}");
        assert!(
            names.contains(&"What Nuance Live is [#what-it-is]".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"Guide {#guide}".to_string()), "{names:?}");
    }

    #[test]
    fn zoom_heading_plain_text_keeps_ambiguity_across_explicit_ids() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/docs";
        let source = "## FAQ [#first]\n\nfirst body\n\n## FAQ [#second]\n\nsecond body\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-explicit-ambiguous", url, "FAQ", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        let ambiguous = ask("FAQ");
        assert_eq!(ambiguous.data["kind"], "ambiguous_symbol", "{ambiguous:?}");
        let first = ask("#first");
        assert!(first.success, "#first: {first:?}");
        let second = ask("#second");
        assert!(second.success, "#second: {second:?}");
    }

    #[test]
    fn zoom_heading_full_name_selects_single_explicit_id() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/docs";
        let source = "## FAQ [#first]\n\nfirst body\n\n## FAQ [#second]\n\nsecond body\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-full-name", url, "FAQ", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        // The plain title stays ambiguous, but each full name with its
        // explicit id selects exactly one heading.
        let ambiguous = ask("FAQ");
        assert_eq!(ambiguous.data["kind"], "ambiguous_symbol", "{ambiguous:?}");
        let first = ask("FAQ [#first]");
        assert!(first.success, "FAQ [#first]: {first:?}");
        assert_eq!(first.data["kind"], "heading", "{first:?}");
        assert!(
            first.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("first body"),
            "{first:?}"
        );
        let second = ask("FAQ [#second]");
        assert!(second.success, "FAQ [#second]: {second:?}");
        assert_eq!(second.data["kind"], "heading", "{second:?}");
        assert!(
            second.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("second body"),
            "{second:?}"
        );
    }

    #[test]
    fn zoom_heading_normalized_full_name_wins_over_shared_explicit_id() {
        // The raw full-name tier misses when only spacing differs
        // (`First  topic` vs `First topic`), so without a normalized full-name
        // tier the id-only fallback selects both headings sharing `[#shared]`
        // as ambiguous instead of the one the query names.
        fn heading(name: &str, start_line: u32) -> SymbolMatch {
            SymbolMatch {
                file: "shared-explicit-id.md".to_string(),
                symbol: Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Heading,
                    range: Range {
                        start_line,
                        start_col: 0,
                        end_line: start_line,
                        end_col: 1,
                    },
                    signature: None,
                    scope_chain: Vec::new(),
                    exported: false,
                    parent: None,
                },
            }
        }

        let headings = vec![
            heading("First  topic [#shared]", 1),
            heading("Second topic [#shared]", 3),
        ];
        let matched = match_heading_identity(&headings, "First topic [#shared]", &[]);
        assert_eq!(
            matched.len(),
            1,
            "normalized full name must select one heading: {matched:?}"
        );
        assert_eq!(matched[0].symbol.name, "First  topic [#shared]");
    }

    #[test]
    fn zoom_heading_plain_text_selects_bare_over_id_suffix() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/docs";
        let source = "## FAQ\n\nbare body\n\n## FAQ [#second]\n\nsecond body\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-mixed-bare-id", url, "FAQ", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        // The outline lists `FAQ` and `FAQ [#second]`; each listed name must
        // select its heading, so the exact raw-name tier wins for the bare
        // title instead of leaving it ambiguous with no selecting name.
        let bare = ask("FAQ");
        assert!(bare.success, "FAQ: {bare:?}");
        assert_eq!(bare.data["kind"], "heading", "{bare:?}");
        assert!(
            bare.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("bare body"),
            "{bare:?}"
        );
        // The full name with its explicit id still selects exactly one heading.
        let second = ask("FAQ [#second]");
        assert!(second.success, "FAQ [#second]: {second:?}");
        assert_eq!(second.data["kind"], "heading", "{second:?}");
        assert!(
            second.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("second body"),
            "{second:?}"
        );
        let anchor = ask("#second");
        assert!(anchor.success, "#second: {anchor:?}");
        assert_eq!(anchor.data["kind"], "heading", "{anchor:?}");
        assert!(
            anchor.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("second body"),
            "{anchor:?}"
        );
    }

    #[test]
    fn zoom_heading_hash_text_beats_anchor_match() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/docs";
        let source = "## #include\n\ninclude body\n\n## Other\n\nother body\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-hash-text", url, "#include", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        // The leading `#` also starts anchor matching, but the exact raw-name
        // tier runs first so `#include` selects the heading with that text.
        let found = ask("#include");
        assert!(found.success, "#include: {found:?}");
        assert_eq!(found.data["kind"], "heading", "{found:?}");
        assert!(
            found.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("include body"),
            "{found:?}"
        );
        let other = ask("Other");
        assert!(other.success, "Other: {other:?}");
        assert_eq!(other.data["kind"], "heading", "{other:?}");
        assert!(
            other.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("other body"),
            "{other:?}"
        );
    }

    #[test]
    fn zoom_heading_anchor_id_wins_over_slug_collision() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let url = "https://example.com/docs";
        let source = "## FAQ [#faq]\n\nfaq body\n\n## FAQ [#other]\n\nother body\n";
        std::fs::write(&path, source).unwrap();
        let req = make_zoom_request("heading-anchor-slug", url, "FAQ", None);
        let ask = |name: &str| {
            zoom_one_symbol(
                &req,
                &ctx,
                &path,
                url,
                &ZoomSource::new(source),
                name,
                0,
                false,
                &mut ZoomAnalysisMemo::default(),
            )
        };

        // Both stripped titles slug to `faq`, so the slug fallback alone would
        // stay ambiguous. The explicit id tier must win for `#faq`.
        let ambiguous = ask("FAQ");
        assert_eq!(ambiguous.data["kind"], "ambiguous_symbol", "{ambiguous:?}");
        let faq = ask("#faq");
        assert!(faq.success, "#faq: {faq:?}");
        assert_eq!(faq.data["kind"], "heading", "{faq:?}");
        assert!(
            faq.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("faq body"),
            "{faq:?}"
        );
        let other = ask("#other");
        assert!(other.success, "#other: {other:?}");
        assert_eq!(other.data["kind"], "heading", "{other:?}");
        assert!(
            other.data["content"]
                .as_str()
                .unwrap_or_default()
                .contains("other body"),
            "{other:?}"
        );
    }

    #[test]
    fn zoom_heading_explicit_anchor_collision_stays_ambiguous() {
        // Mirrors the HTML integration fixture without needing the daemon: two
        // headings share one explicit id, and another explicit id collides with
        // a different heading's text slug. Both `#` lookups must stay ambiguous.
        fn heading(name: &str, start_line: u32) -> SymbolMatch {
            SymbolMatch {
                file: "anchor-collisions.html".to_string(),
                symbol: Symbol {
                    name: name.to_string(),
                    kind: SymbolKind::Heading,
                    range: Range {
                        start_line,
                        start_col: 0,
                        end_line: start_line,
                        end_col: 1,
                    },
                    signature: None,
                    scope_chain: Vec::new(),
                    exported: false,
                    parent: None,
                },
            }
        }

        let headings = vec![
            heading("First Duplicate", 1),
            heading("Second Duplicate", 3),
            heading("Explicit Owner", 5),
            heading("Collision", 7),
        ];
        let anchors = vec![
            HeadingAnchor {
                start_line: 1,
                start_col: 0,
                id: "duplicate".to_string(),
            },
            HeadingAnchor {
                start_line: 3,
                start_col: 0,
                id: "duplicate".to_string(),
            },
            HeadingAnchor {
                start_line: 5,
                start_col: 0,
                id: "collision".to_string(),
            },
        ];

        let duplicates = match_heading_identity(&headings, "#duplicate", &anchors);
        assert_eq!(
            duplicates.len(),
            2,
            "duplicated explicit id must stay ambiguous: {duplicates:?}"
        );
        let collisions = match_heading_identity(&headings, "#collision", &anchors);
        assert_eq!(
            collisions.len(),
            2,
            "explicit id colliding with another heading's slug must stay ambiguous: {collisions:?}"
        );
        let names: Vec<&str> = collisions
            .iter()
            .map(|candidate| candidate.symbol.name.as_str())
            .collect();
        assert!(names.contains(&"Explicit Owner"), "{names:?}");
        assert!(names.contains(&"Collision"), "{names:?}");
    }

    #[test]
    fn zoom_heading_ambiguity_menu_names_round_trip() {
        let ctx = make_ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("converted.md");
        let source = "## FAQ [#first]\n\nfirst body\n\n## FAQ [#second]\n\nsecond body\n";
        std::fs::write(&path, source).unwrap();
        let ambiguous = zoom_fixture(&ctx, &path, "FAQ");
        assert_eq!(ambiguous["kind"], "ambiguous_symbol", "{ambiguous:?}");
        let content = ambiguous["content"].as_str().expect("ambiguity content");
        let suggestions = content
            .lines()
            .filter_map(|line| {
                let (_, rest) = line.split_once("- `")?;
                let (selector, _) = rest.split_once('`')?;
                Some(selector)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            suggestions,
            ["FAQ [#first]", "FAQ [#second]"],
            "ambiguity menu must suggest full names with explicit ids: {content}"
        );
        let candidates = ambiguous["candidates"].as_array().expect("candidates");
        for (suggestion, candidate) in suggestions.iter().zip(candidates.iter()) {
            let retry = zoom_fixture(&ctx, &path, suggestion);
            assert_eq!(retry["success"], true, "{suggestion}: {retry}");
            assert_ne!(retry["kind"], "ambiguous_symbol", "{suggestion}: {retry}");
            assert_eq!(candidate["qualified_name"], *suggestion);
            assert_eq!(retry["range"], candidate["range"]);
        }
        // Mixed bare-plus-id page: the outline lists `FAQ` and `FAQ [#second]`
        // with no ambiguity menu for the bare title, so check directly that
        // every listed name (plus the anchor alone) selects exactly one heading.
        let mixed_path = dir.path().join("mixed.md");
        std::fs::write(
            &mixed_path,
            "## FAQ\n\nbare body\n\n## FAQ [#second]\n\nsecond body\n",
        )
        .unwrap();
        for (selector, body) in [
            ("FAQ", "bare body"),
            ("FAQ [#second]", "second body"),
            ("#second", "second body"),
        ] {
            let retry = zoom_fixture(&ctx, &mixed_path, selector);
            assert_eq!(retry["success"], true, "{selector}: {retry}");
            assert_ne!(retry["kind"], "ambiguous_symbol", "{selector}: {retry}");
            assert!(
                retry["content"].as_str().unwrap_or_default().contains(body),
                "{selector}: {retry}"
            );
        }
    }

    #[test]
    fn zoom_missing_file_steers_to_a_replacement_path() {
        let ctx = make_ctx();
        let path = fixture_path("does-not-exist.ts");
        let req = make_zoom_request(
            "steer-missing-file",
            path.to_str().unwrap(),
            "compute",
            None,
        );

        let response = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        let message = response["message"].as_str().unwrap();
        assert_eq!(response["code"], "file_not_found");
        assert!(message.contains(RETRY_UNCHANGED_ZOOM_MESSAGE));
        assert!(message.contains("Set `target` to an existing file path"));
        assert!(!message.contains("`file`"));
    }

    #[test]
    fn zoom_ambiguous_menu_says_to_pick_a_listed_name() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_steering.ts");
        let req = make_zoom_request("steer-ambiguous", path.to_str().unwrap(), "run", None);

        let response = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        let content = response["content"].as_str().unwrap();
        assert_eq!(response["kind"], "ambiguous_symbol");
        assert!(
            content.contains(RETRY_UNCHANGED_ZOOM_MESSAGE),
            "expected ambiguous-name menu, got: {content}"
        );
        assert!(content.contains("pass the backticked name as `symbols`"));
    }

    #[test]
    fn zoom_ambiguous_selectors_keep_systemverilog_scopes_and_rust_impl_owners() {
        let candidate = |file: &str, scopes: &[&str], parent: &str, line| SymbolMatch {
            file: file.into(),
            symbol: Symbol {
                name: "run".into(),
                kind: SymbolKind::Method,
                range: Range {
                    start_line: line,
                    start_col: 0,
                    end_line: line,
                    end_col: 0,
                },
                signature: None,
                scope_chain: scopes.iter().map(|name| (*name).into()).collect(),
                exported: false,
                parent: Some(parent.into()),
            },
        };
        let systemverilog = [
            candidate("design.sv", &["p", "A"], "A", 1),
            candidate("design.sv", &["p", "B"], "B", 3),
        ];
        assert_eq!(
            ambiguous_symbol_selectors(&systemverilog, Some(LangId::SystemVerilog), "run", "::"),
            ["p::A::run", "p::B::run"]
        );

        let rust = [
            candidate("owners.rs", &["A<u8>"], "A", 2),
            candidate("owners.rs", &["B<u8>"], "B", 4),
        ];
        assert_eq!(
            ambiguous_symbol_selectors(&rust, Some(LangId::Rust), "run", "."),
            ["A.run#L3", "B.run#L5"]
        );
    }

    #[test]
    fn zoom_ambiguous_suggestions_round_trip_as_symbols() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_ambiguous_publish.ts");
        let request =
            make_zoom_request("publish-ambiguous", path.to_str().unwrap(), "publish", None);

        let ambiguous = serde_json::to_value(handle_zoom(&request, &ctx)).unwrap();
        assert_eq!(ambiguous["kind"], "ambiguous_symbol");
        let content = ambiguous["content"].as_str().expect("ambiguity content");
        let suggestions = content
            .lines()
            .filter_map(|line| {
                let (_, rest) = line.split_once("- `")?;
                let (selector, _) = rest.split_once('`')?;
                Some(selector)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            suggestions,
            ["Runtime.publish", "SnapshotStore.publish"],
            "suggestions must be directly usable symbol selectors: {content}"
        );
        assert!(content.contains(
            "- `Runtime.publish` — publish(receipt: string, rawPatch: string): string (lines 2-4)"
        ));
        assert!(content.contains(
            "- `SnapshotStore.publish` — publish(receipt: string, rawPatch: string): string (lines 8-10)"
        ));

        let candidates = ambiguous["candidates"].as_array().expect("candidates");
        for ((suggestion, marker), candidate) in suggestions
            .iter()
            .zip(["runtime:", "snapshot:"])
            .zip(candidates.iter())
        {
            let request = serde_json::json!({
                "id": format!("publish-{suggestion}"),
                "command": "zoom",
                "file": path,
                "symbols": suggestion,
            });
            let response = serde_json::to_value(handle_zoom(
                &serde_json::from_value(request).expect("zoom request"),
                &ctx,
            ))
            .unwrap();
            assert_eq!(response["success"], true, "{suggestion}: {response:?}");
            assert_ne!(response["kind"], "ambiguous_symbol", "{suggestion}");
            assert_eq!(candidate["qualified_name"], *suggestion);
            assert_eq!(response["range"], candidate["range"]);
            assert!(response["content"].as_str().unwrap().contains(marker));
        }
    }

    #[test]
    fn zoom_ambiguous_rust_function_and_method_selectors_round_trip() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("owners.rs");
        std::fs::write(
            &path,
            "struct Views;\nimpl Views {\n    fn held(&self) { let method_marker = 1; }\n}\n\nfn held() { let function_marker = 2; }\n",
        )
        .unwrap();
        let ctx = make_ctx();
        let ambiguous = zoom_fixture(&ctx, &path, "held");
        assert_eq!(ambiguous["kind"], "ambiguous_symbol", "{ambiguous}");
        let candidates = ambiguous["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        for (selector, marker) in [
            ("Views.held", "method_marker"),
            ("held#L6", "function_marker"),
        ] {
            let candidate = candidates
                .iter()
                .find(|c| c["qualified_name"] == selector)
                .unwrap();
            assert!(ambiguous["content"]
                .as_str()
                .unwrap()
                .contains(&format!("`{selector}`")));
            let result = zoom_fixture(&ctx, &path, selector);
            assert_eq!(result["success"], true, "{selector}: {result}");
            assert_ne!(result["kind"], "ambiguous_symbol", "{selector}: {result}");
            assert_eq!(result["range"], candidate["range"]);
            assert!(
                result["content"].as_str().unwrap().contains(marker),
                "{selector}: {result}"
            );
        }
    }

    #[test]
    fn zoom_same_line_rust_function_and_method_selectors_round_trip() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("owners.rs");
        std::fs::write(&path, "struct Views; impl Views { fn held(&self) { let method_marker = 1; } } fn held() { let function_marker = 2; }\n").unwrap();
        let ctx = make_ctx();
        let ambiguous = zoom_fixture(&ctx, &path, "held");
        assert_eq!(ambiguous["kind"], "ambiguous_symbol", "{ambiguous}");
        let candidates = ambiguous["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        for (selector, marker) in [
            ("Views.held", "method_marker"),
            ("held#L1", "function_marker"),
        ] {
            let candidate = candidates
                .iter()
                .find(|c| c["qualified_name"] == selector)
                .unwrap();
            let result = zoom_fixture(&ctx, &path, selector);
            assert_eq!(result["success"], true, "{selector}: {result}");
            assert_ne!(result["kind"], "ambiguous_symbol", "{selector}: {result}");
            assert_eq!(result["range"], candidate["range"]);
            assert!(
                result["content"].as_str().unwrap().contains(marker),
                "{selector}: {result}"
            );
        }
    }

    struct SameLineProvider(Vec<Symbol>);

    impl LanguageProvider for SameLineProvider {
        fn resolve_symbol(
            &self,
            file: &Path,
            name: &str,
        ) -> Result<Vec<SymbolMatch>, crate::error::AftError> {
            Ok(self
                .0
                .iter()
                .filter(|symbol| {
                    symbol.name == name || qualified_symbol_name_with_separator(symbol, ".") == name
                })
                .cloned()
                .map(|symbol| SymbolMatch {
                    file: file.display().to_string(),
                    symbol,
                })
                .collect())
        }

        fn list_symbols(&self, _file: &Path) -> Result<Vec<Symbol>, crate::error::AftError> {
            Ok(self.0.clone())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn same_line_ctx(parents: &[Option<&str>]) -> AppContext {
        let symbols = parents
            .iter()
            .enumerate()
            .map(|(index, parent)| Symbol {
                name: "held".into(),
                kind: if parent.is_some() {
                    SymbolKind::Method
                } else {
                    SymbolKind::Function
                },
                range: Range {
                    start_line: 0,
                    start_col: index as u32 * 10,
                    end_line: 0,
                    end_col: index as u32 * 10 + 9,
                },
                signature: Some("fn held()".into()),
                scope_chain: parent.iter().map(|name| (*name).to_string()).collect(),
                exported: false,
                parent: parent.map(str::to_string),
            })
            .collect();
        crate::test_context(Box::new(SameLineProvider(symbols)), Config::default())
    }

    #[test]
    fn zoom_same_line_duplicate_names_are_not_offered_as_selectors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("duplicates.rs");
        std::fs::write(
            &path,
            "fn held() { let first = 1; } fn held() { let second = 2; }\n",
        )
        .unwrap();
        let ctx = same_line_ctx(&[None, None]);
        for query in ["held", "held#L1"] {
            let ambiguous = zoom_fixture(&ctx, &path, query);
            assert_eq!(ambiguous["kind"], "ambiguous_symbol", "{ambiguous}");
            let candidates = ambiguous["candidates"].as_array().unwrap();
            assert_eq!(candidates.len(), 2);
            assert!(candidates
                .iter()
                .all(|candidate| candidate.get("qualified_name").is_none()));
            let content = ambiguous["content"].as_str().unwrap();
            assert!(
                !content.contains("Pick one of these qualified names"),
                "{content}"
            );
            assert!(!content.contains("`held#L1`"), "{content}");
            assert_eq!(content.matches("(lines 1-1)").count(), 2, "{content}");
        }
    }

    #[test]
    fn zoom_mixed_selectable_and_unselectable_candidates() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("owners.rs");
        std::fs::write(&path, "struct Views; impl Views { fn held(&self) {} fn held(&self) {} } fn held() { let module_marker = 1; }\n").unwrap();
        let ctx = same_line_ctx(&[Some("Views"), Some("Views"), None]);
        let ambiguous = zoom_fixture(&ctx, &path, "held");
        assert_eq!(ambiguous["kind"], "ambiguous_symbol", "{ambiguous}");
        let candidates = ambiguous["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 3);
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c.get("qualified_name").is_none())
                .count(),
            2
        );
        assert_eq!(
            candidates
                .iter()
                .filter(|c| c["qualified_name"] == "held#L1")
                .count(),
            1
        );
        let content = ambiguous["content"].as_str().unwrap();
        assert!(
            content.contains("Pick one of these qualified names"),
            "{content}"
        );
        assert!(!content.contains("`Views.held#L1`"), "{content}");
        let result = zoom_fixture(&ctx, &path, "held#L1");
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .contains("module_marker"),
            "{result}"
        );
    }

    #[test]
    fn zoom_accepts_a_pasted_ambiguity_menu_line() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_ambiguous_publish.ts");
        let request = make_zoom_request(
            "pasted-menu-source",
            path.to_str().unwrap(),
            "publish",
            None,
        );
        let ambiguous = serde_json::to_value(handle_zoom(&request, &ctx)).unwrap();
        let candidate = ambiguous["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["qualified_name"] == "Runtime.publish")
            .unwrap();
        let menu_line = ambiguous["content"]
            .as_str()
            .unwrap()
            .lines()
            .find(|line| line.contains("Runtime.publish"))
            .unwrap();

        let request = serde_json::json!({
            "id": "pasted-menu-line",
            "command": "zoom",
            "file": path,
            "symbols": menu_line,
        });
        let response = serde_json::to_value(handle_zoom(
            &serde_json::from_value(request).expect("zoom request"),
            &ctx,
        ))
        .unwrap();
        assert_eq!(response["success"], true, "{response:?}");
        assert_eq!(response["range"], candidate["range"]);
        assert!(response["content"].as_str().unwrap().contains("runtime:"));
    }

    #[test]
    fn zoom_ambiguous_suggestions_use_line_anchors_when_qualified_names_collide() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("duplicate-publish.ts");
        std::fs::write(
            &path,
            "class Runtime {\n  publish(): string { return \"first\"; }\n  publish(): string { return \"second\"; }\n}\n",
        )
        .unwrap();
        let ctx = make_ctx();
        let request =
            make_zoom_request("duplicate-publish", path.to_str().unwrap(), "publish", None);

        let ambiguous = serde_json::to_value(handle_zoom(&request, &ctx)).unwrap();
        assert_eq!(ambiguous["kind"], "ambiguous_symbol");
        let content = ambiguous["content"].as_str().expect("ambiguity content");
        let suggestions = content
            .lines()
            .filter_map(|line| {
                let (_, rest) = line.split_once("- `")?;
                let (selector, _) = rest.split_once('`')?;
                Some(selector)
            })
            .collect::<Vec<_>>();
        assert_eq!(suggestions, ["Runtime.publish#L2", "Runtime.publish#L3"]);

        for ((suggestion, marker), candidate) in suggestions
            .iter()
            .zip(["first", "second"])
            .zip(ambiguous["candidates"].as_array().unwrap())
        {
            let request = serde_json::json!({
                "id": format!("duplicate-{suggestion}"),
                "command": "zoom",
                "file": path.to_str().unwrap(),
                "symbols": suggestion,
            });
            let response = serde_json::to_value(handle_zoom(
                &serde_json::from_value(request).expect("zoom request"),
                &ctx,
            ))
            .unwrap();
            assert_eq!(response["success"], true, "{suggestion}: {response:?}");
            assert_eq!(candidate["qualified_name"], *suggestion);
            assert_eq!(response["range"], candidate["range"]);
            assert!(response["content"].as_str().unwrap().contains(marker));
        }
    }

    #[test]
    fn zoom_container_menu_says_to_pick_a_listed_member() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("large-container.ts");
        std::fs::write(
            &path,
            format!(
                "class LargeContainer {{\n  member(): void {{}}{}\n}}\n",
                "\n".repeat(151)
            ),
        )
        .unwrap();
        let ctx = make_ctx();
        let req = make_zoom_request(
            "steer-container",
            path.to_str().unwrap(),
            "LargeContainer",
            None,
        );

        ZOOM_BODY_JOIN_BYTES.with(|bytes| bytes.set(0));
        let response = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        let content = response["content"].as_str().unwrap();
        assert!(response["success"].as_bool().unwrap());
        let joined = ZOOM_BODY_JOIN_BYTES.with(|bytes| bytes.get());
        assert_eq!(joined, 0, "member menus must not build the discarded body");
        let source = std::fs::read_to_string(&path).unwrap();
        let lines = source.lines().collect::<Vec<_>>();
        let symbol = ctx
            .provider()
            .list_symbols(&path)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.name == "LargeContainer")
            .unwrap();
        let baseline_joined_bytes = lines
            [symbol.range.start_line as usize..=symbol.range.end_line as usize]
            .join("\n")
            .len();
        eprintln!(
            "container discarded body bytes: baseline {}, deferred {}",
            baseline_joined_bytes, joined
        );
        assert!(
            content.contains(RETRY_UNCHANGED_ZOOM_MESSAGE),
            "expected member menu, got: {content}"
        );
        assert!(content.contains("Pick one of the listed member names"));

        let disabled_ctx = make_ctx();
        disabled_ctx.update_config(|config| {
            config.disabled_tools.push("aft_zoom".to_string());
        });
        let disabled = serde_json::to_value(handle_zoom(&req, &disabled_ctx)).unwrap();
        let disabled_content = disabled["content"].as_str().unwrap();
        assert!(disabled_content.contains("member-signature menu; read a member for its body"));
        assert!(disabled_content.contains("Pick one of the listed member names and read it"));
        assert!(!disabled_content.contains("aft_zoom"));
    }

    fn assert_heading_miss_steering(fixture: &str) {
        let ctx = make_ctx();
        let path = fixture_path(fixture);
        let req = make_zoom_request(
            "steer-heading",
            path.to_str().unwrap(),
            "Installation Gude",
            None,
        );

        let response = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        let message = response["message"].as_str().unwrap();
        assert_eq!(response["code"], "symbol_not_found");
        assert!(message.contains(RETRY_UNCHANGED_ZOOM_MESSAGE));
        assert!(message.contains("Choose one of these names from the document outline"));
        assert!(message.contains("`Installation Guide` (lines"));
    }

    // --- Helpers ---

    fn make_zoom_request(
        id: &str,
        file: &str,
        symbol: &str,
        context_lines: Option<u64>,
    ) -> RawRequest {
        let mut json = serde_json::json!({
            "id": id,
            "command": "zoom",
            "file": file,
            "symbol": symbol,
        });
        if let Some(cl) = context_lines {
            json["context_lines"] = serde_json::json!(cl);
        }
        serde_json::from_value(json).unwrap()
    }

    fn make_zoom_request_cg(id: &str, file: &str, symbol: &str) -> RawRequest {
        let mut req = make_zoom_request(id, file, symbol, None);
        req.params["callgraph"] = serde_json::json!(true);
        req
    }

    fn make_raw_request(_id: &str, json_str: &str) -> RawRequest {
        serde_json::from_str(json_str).unwrap()
    }

    // --- JSON path resolution tests ---

    fn json_fixture_tree() -> (String, tree_sitter::Tree) {
        json_fixture_tree_named("nested.json")
    }

    fn json_fixture_tree_named(name: &str) -> (String, tree_sitter::Tree) {
        let source = std::fs::read_to_string(fixture_path(name)).unwrap();
        let mut parser = FileParser::new();
        let path = fixture_path(name);
        let (tree, _) = parser.parse(&path).unwrap();
        (source, tree.clone())
    }

    fn assert_json_zoom_resolves(fixture: &str, query: &str, expected_fragment: &str) {
        let ctx = make_ctx();
        let path = fixture_path(fixture);
        let req = make_zoom_request("json-regression", path.to_str().unwrap(), query, None);
        let json = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
        assert_eq!(json["success"], true, "JSON zoom should succeed: {json}");
        assert_eq!(json["name"], query);
        assert!(
            json["content"]
                .as_str()
                .unwrap_or_default()
                .contains(expected_fragment),
            "JSON zoom content should contain {expected_fragment:?}: {json}"
        );
    }

    #[test]
    fn json_path_resolves_nested_object() {
        let (source, tree) = json_fixture_tree();
        let resolved = json_path_resolve(
            &source,
            &tree.root_node(),
            "registration_profile_manifest.nested.deep",
        )
        .expect("path should resolve");
        assert_eq!(resolved.path, "registration_profile_manifest.nested.deep");
        assert_eq!(node_text(&source, &resolved.node).trim(), "\"value\"");
    }

    #[test]
    fn json_zoom_resolves_leading_line_comments() {
        assert_json_zoom_resolves(
            "zoom_jsonc_leading_line_comments.jsonc",
            "chains",
            "\"executor\"",
        );
    }

    #[test]
    fn json_zoom_resolves_leading_block_comment() {
        assert_json_zoom_resolves(
            "zoom_jsonc_leading_block_comment.jsonc",
            "chains",
            "\"executor\"",
        );
    }

    #[test]
    fn json_zoom_resolves_blank_lines_before_document() {
        assert_json_zoom_resolves("zoom_json_blank_lines.json", "chains", "\"executor\"");
    }

    #[test]
    fn json_zoom_resolves_comments_inside_object() {
        assert_json_zoom_resolves("zoom_json_comments_inside.jsonc", "chains", "\"executor\"");
    }

    #[test]
    fn json_zoom_batches_share_one_tree_per_file_and_keep_each_response() {
        let ctx = make_ctx();
        let first = fixture_path("nested.json");
        let second = fixture_path("zoom_jsonc_leading_line_comments.jsonc");
        let cases = [
            (&first, "servers"),
            (&second, "chains"),
            (&first, "servers[0].name"),
            (&first, "literal.dotted.key"),
            (&second, "chains.executor.entries[1].model"),
            (&first, "servers[7].name"),
        ];
        for callgraph in [false, true] {
            let run = |queries: &[(&PathBuf, &str)]| {
                let targets: Vec<_> = queries
                    .iter()
                    .map(|(file, symbol)| serde_json::json!({ "file": file, "symbol": symbol }))
                    .collect();
                let req = serde_json::from_value(serde_json::json!({
                    "id": "json-zoom-batch", "command": "zoom", "targets": targets,
                    "callgraph": callgraph, "context_lines": 0,
                }))
                .unwrap();
                serde_json::to_value(handle_zoom(&req, &ctx)).unwrap()
            };
            ZOOM_JSON_PARSES.with(|count| count.set(0));
            let batch = run(&cases);
            assert_eq!(ZOOM_JSON_PARSES.with(|count| count.get()), 2);
            let entries = batch["targets"].as_array().unwrap();
            assert_eq!(entries.len(), cases.len());
            for (case, entry) in cases.iter().zip(entries) {
                let individual = run(std::slice::from_ref(case));
                assert_eq!(entry, &individual["targets"][0]);
            }
            assert_eq!(entries[0]["response"]["success"], true);
            assert_eq!(entries[3]["response"]["code"], "ambiguous_match");
            assert_eq!(entries[5]["response"]["code"], "symbol_not_found");

            let req = serde_json::from_value(serde_json::json!({
                "id": "json-zoom-batch", "command": "zoom", "file": first,
                "symbols": ["servers", "servers[0].name"],
                "callgraph": callgraph, "context_lines": 0,
            }))
            .unwrap();
            ZOOM_JSON_PARSES.with(|count| count.set(0));
            let same_file = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();
            assert_eq!(ZOOM_JSON_PARSES.with(|count| count.get()), 1);
            assert_eq!(same_file["symbols"][0]["response"], entries[0]["response"]);
            assert_eq!(same_file["symbols"][1]["response"], entries[2]["response"]);
        }
    }

    /// Lookups in one file show lines of the same text, so where its lines
    /// start is worked out once, also in a file that a re-export leads to.
    #[test]
    fn zoom_batches_build_one_line_table_per_shown_file() {
        const NAMES: usize = 40;
        let ctx = make_ctx();
        let root = tempfile::tempdir().unwrap();
        let dir = crate::path_identity::canonicalize_normalized(root.path());
        let functions = |prefix: &str| {
            (0..NAMES)
                .map(|index| {
                    format!("export function {prefix}{index}() {{\r\n  return {index};\r\n}}\n\n")
                })
                .collect::<String>()
        };
        let named: Vec<String> = (0..NAMES).map(|index| format!("far{index}")).collect();
        let local = dir.join("local.ts");
        let barrel = dir.join("barrel.ts");
        std::fs::write(&local, functions("near")).unwrap();
        std::fs::write(dir.join("impl.ts"), functions("far")).unwrap();
        std::fs::write(
            &barrel,
            format!("export {{ {} }} from './impl';\n", named.join(", ")),
        )
        .unwrap();

        // The entries of the reply to `targets`, and how many files were read
        // as targets, read behind a re-export, and split into lines.
        let run = |targets: serde_json::Value| {
            let req = serde_json::from_value(serde_json::json!({
                "id": "line-tables", "command": "zoom", "targets": targets,
                "context_lines": 2,
            }))
            .unwrap();
            for count in [&ZOOM_FILE_READS, &ZOOM_FOLLOWED_READS, &ZOOM_LINE_TABLES] {
                count.with(|count| count.set(0));
            }
            let reply = handle_zoom(&req, &ctx);
            assert!(reply.success, "{:?}", reply.data);
            let entries = reply.data["targets"].as_array().unwrap().clone();
            let work = [&ZOOM_FILE_READS, &ZOOM_FOLLOWED_READS, &ZOOM_LINE_TABLES]
                .map(|count| count.with(|count| count.get()));
            (entries, work)
        };
        let alone = |file: &Path, name: &str, work: [usize; 3]| {
            let (mut entries, counted) = run(serde_json::json!([{"file": file, "symbol": name}]));
            assert_eq!(counted, work, "{name}");
            assert_eq!(
                entries[0]["response"]["success"], true,
                "{name}: {entries:?}"
            );
            entries.remove(0)
        };
        for count in [1, 10, NAMES] {
            let near: Vec<String> = (0..count).map(|index| format!("near{index}")).collect();
            let (entries, work) = run(serde_json::json!([{"file": local, "symbols": near}]));
            assert_eq!(work, [1, 0, 1], "{count} names");
            assert_eq!(entries.len(), count);
            for (entry, name) in entries.iter().zip(&near) {
                assert_eq!(*entry, alone(&local, name, [1, 0, 1]));
            }

            let far = &named[..count];
            let (entries, work) = run(serde_json::json!([{"file": barrel, "symbols": far}]));
            assert_eq!(work, [1, 1, 1], "{count} names behind a re-export");
            assert_eq!(entries.len(), count);
            for (index, (entry, name)) in entries.iter().zip(far).enumerate() {
                assert_eq!(*entry, alone(&barrel, name, [1, 1, 1]));
                assert_eq!(
                    entry["response"]["content"],
                    format!("export function far{index}() {{\n  return {index};\n}}")
                );
            }
        }

        let interleaved: Vec<_> = (0..10)
            .flat_map(|index| {
                [
                    serde_json::json!({"file": local, "symbol": format!("near{index}")}),
                    serde_json::json!({"file": barrel, "symbol": format!("far{index}")}),
                ]
            })
            .collect();
        let (entries, work) = run(interleaved.into());
        assert_eq!(work, [2, 1, 2]);
        assert_eq!(entries.len(), 20);
        for (index, pair) in entries.chunks(2).enumerate() {
            assert_eq!(pair[0], alone(&local, &format!("near{index}"), [1, 0, 1]));
            assert_eq!(pair[1], alone(&barrel, &format!("far{index}"), [1, 1, 1]));
        }
    }

    #[test]
    fn a_followed_file_is_read_again_only_when_it_changed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("impl.ts");
        std::fs::write(&path, "one\n").unwrap();
        let mut analysis = ZoomAnalysisMemo::default();
        ZOOM_FOLLOWED_READS.with(|count| count.set(0));
        for _ in 0..3 {
            let source = analysis.followed_source(&path).unwrap();
            assert_eq!(source.lines(0..1), ["one"]);
        }
        assert_eq!(ZOOM_FOLLOWED_READS.with(|count| count.get()), 1);

        std::fs::write(&path, "another\ntext\n").unwrap();
        let source = analysis.followed_source(&path).unwrap();
        assert_eq!(source.lines(0..2), ["another", "text"]);
        assert_eq!(ZOOM_FOLLOWED_READS.with(|count| count.get()), 2);

        // Known bytes are no answer for a file that cannot be opened now.
        std::fs::remove_file(&path).unwrap();
        assert!(analysis.followed_source(&path).is_none());
    }

    #[test]
    fn zoom_source_lines_are_those_of_the_text() {
        for text in [
            "",
            "\n",
            "a",
            "a\n",
            "a\r\n",
            "a\r",
            "\r\n\r\n",
            "a\n\nb",
            "a\r\r\nb\r",
            "é\n界",
        ] {
            let source = ZoomSource::new(text);
            let expected: Vec<&str> = text.lines().collect();
            assert_eq!(source.line_count(), expected.len(), "{text:?}");
            assert_eq!(source.lines(0..source.line_count()), expected, "{text:?}");
        }
    }

    /// Finding the keys of a downloaded JSON document reads all of it, so the
    /// lookups of one call share them and need no lines.
    #[test]
    fn json_url_zoom_batches_scan_the_document_once() {
        use crate::commands::url_output::{JsonKeys, JSON_KEY_SCANS};
        let url = "https://example.com/data";
        let path = PathBuf::from("/cache/data.json");
        let source = "{\"a\": 1, \"b\": {\"c\": [1, 2]}, \"a\": 3, \"cut\": [1, 2";
        let ctx = make_ctx();
        let req = make_zoom_request("url-keys", url, "a", None);
        let names = ["a", "b", "cut", "absent", "a", "gone"];

        JSON_KEY_SCANS.with(|count| count.set(0));
        ZOOM_LINE_TABLES.with(|count| count.set(0));
        let mut memo = ZoomTargetMemo::default();
        memo.files.insert(
            url.to_string(),
            (path.clone(), ZoomInput::Source(ZoomSource::new(source))),
        );
        let targets: Vec<_> = names
            .iter()
            .map(|name| zoom_one_target_response(&req, &ctx, url, name, 3, false, &mut memo))
            .collect();
        assert_eq!(JSON_KEY_SCANS.with(|count| count.replace(0)), 1);

        let batch = zoom_batch_symbols(
            &req,
            &ctx,
            &path,
            url,
            &ZoomSource::new(source),
            &names.map(String::from),
            3,
            false,
        );
        assert_eq!(JSON_KEY_SCANS.with(|count| count.replace(0)), 1);
        assert_eq!(ZOOM_LINE_TABLES.with(|count| count.get()), 0);

        for (index, name) in names.iter().enumerate() {
            let expected = JsonKeys::scan(source).preview(&req, source, Some(*name));
            for shared in [
                &targets[index].data,
                &batch.data["symbols"][index]["response"],
            ] {
                assert_eq!(shared["content"], expected.data["content"], "{name}");
                assert_eq!(shared["kind"], expected.data["kind"], "{name}");
            }
        }
        assert_eq!(targets[0].data["content"], "1");
        assert_eq!(targets[1].data["content"], "{\"c\": [1, 2]}");
        assert!(targets[2].data["content"]
            .as_str()
            .unwrap()
            .starts_with("Partial value"));
        assert_eq!(targets[3].data["kind"], "json_keys");
    }

    #[test]
    fn json_zoom_leading_multibyte_comment_keeps_path_and_value_offsets() {
        assert_json_zoom_resolves(
            "zoom_jsonc_leading_line_comments.jsonc",
            "chains.executor.entries[1].model",
            "\"large\"",
        );
    }

    #[test]
    fn json_zoom_miss_reports_actual_deepest_prefix_and_segment() {
        let ctx = make_ctx();
        let path = fixture_path("zoom_json_miss_locus.json");
        let query = "agent.general.model";
        let req = make_zoom_request("json-miss", path.to_str().unwrap(), query, None);
        let json = serde_json::to_value(handle_zoom(&req, &ctx)).unwrap();

        assert_eq!(json["success"], false);
        let message = json["message"].as_str().unwrap();
        assert!(message.starts_with(
            "symbol 'agent.general.model' not found: resolved `agent`, no key `general` — nearest: [general_settings]"
        ));
        assert!(message.contains(RETRY_UNCHANGED_ZOOM_MESSAGE));
    }

    #[test]
    fn json_path_resolves_array_index() {
        let (source, tree) = json_fixture_tree();
        let resolved = json_path_resolve(&source, &tree.root_node(), "servers[0]")
            .expect("path should resolve");
        assert_eq!(resolved.path, "servers[0]");
        assert!(node_text(&source, &resolved.node).contains("primary"));
    }

    #[test]
    fn json_path_resolves_chained_array_index() {
        let (source, tree) = json_fixture_tree();
        let resolved =
            json_path_resolve(&source, &tree.root_node(), "a.b[1].c").expect("path should resolve");
        assert_eq!(resolved.path, "a.b[1].c");
        assert_eq!(node_text(&source, &resolved.node).trim(), "\"second\"");
    }

    #[test]
    fn json_path_resolves_bare_array_index() {
        let (source, tree) = json_fixture_tree();
        let resolved = json_path_resolve(&source, &tree.root_node(), "servers[1].name")
            .expect("path should resolve");
        assert_eq!(resolved.path, "servers[1].name");
        assert_eq!(node_text(&source, &resolved.node).trim(), "\"backup\"");
    }

    #[test]
    fn json_path_miss_returns_none() {
        let (source, tree) = json_fixture_tree();
        assert!(json_path_resolve(
            &source,
            &tree.root_node(),
            "registration_profile_manifest.host_only_allowlis"
        )
        .is_none());
        assert!(json_path_resolve(&source, &tree.root_node(), "servers[9]").is_none());
        assert!(json_path_resolve(&source, &tree.root_node(), "missing").is_none());
    }

    #[test]
    fn json_path_resolves_dotted_query_as_path() {
        // The fixture has BOTH a literal key "literal.dotted.key" and a nested
        // path literal.dotted.key. This unit test exercises the path-walk
        // function directly, which resolves to the nested path-value node.
        let (source, tree) = json_fixture_tree();
        let resolved = json_path_resolve(&source, &tree.root_node(), "literal.dotted.key")
            .expect("path should resolve");
        assert_eq!(node_text(&source, &resolved.node).trim(), "\"path-value\"");
    }

    #[test]
    fn json_miss_details_reports_deepest_prefix() {
        let (source, tree) = json_fixture_tree();
        let (prefix, failing) = json_miss_details(
            &source,
            &tree.root_node(),
            "registration_profile_manifest.host_only_allowlis",
        );
        assert_eq!(prefix, "registration_profile_manifest");
        assert_eq!(failing, "host_only_allowlis");
    }

    #[test]
    fn json_miss_details_single_segment() {
        let (source, tree) = json_fixture_tree();
        let (prefix, failing) = json_miss_details(&source, &tree.root_node(), "missing");
        assert_eq!(prefix, "");
        assert_eq!(failing, "missing");
    }

    #[test]
    fn split_json_path_keeps_bracket_groups() {
        assert_eq!(split_json_path("a.b[0].c"), vec!["a", "b[0]", "c"]);
        assert_eq!(split_json_path("servers[0]"), vec!["servers[0]"]);
        assert_eq!(split_json_path("a.b.c"), vec!["a", "b", "c"]);
    }

    #[test]
    fn parse_json_segment_handles_key_and_index() {
        assert_eq!(parse_json_segment("servers[0]"), (Some("servers"), Some(0)));
        assert_eq!(parse_json_segment("[0]"), (None, Some(0)));
        assert_eq!(parse_json_segment("host"), (Some("host"), None));
    }
}
