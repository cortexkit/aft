//! Opt-in document search and its merge with the finished text ranking.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aft_documents::Format;
use aft_index::grep_executor::documents::{self, rank, DocumentReport, PatternMatches};
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::{paging::ValidatedPageRequest, *};
use crate::commands::grep;
use crate::context::WorkerSearchTool;

#[path = "document_question.rs"]
mod question;

const MAX_HEAD_PASSAGES_PER_FILE: usize = 3;
const DIVERSE_HEAD_LENGTH: usize = 10;

thread_local! {
    static ACTIVE: RefCell<Option<Arc<Documents>>> = const { RefCell::new(None) };
    static NOTE_FENCE: RefCell<Option<Arc<aft_index::data_layer::runtime::DataCheckout>>> = const { RefCell::new(None) };
}

pub(super) fn active() -> Option<Arc<Documents>> {
    ACTIVE.with(|state| state.borrow().clone())
}

pub(super) struct Documents {
    hits: Vec<rank::Hit>,
    pattern_files: BTreeMap<PathBuf, u32>,
    prose_files: HashSet<PathBuf>,
    pattern_total: usize,
    pattern_examined: usize,
    pattern_capped: bool,
    exact_before_diversity: bool,
    report: DocumentReport,
}

pub(super) fn held_code_note(path: &Path) -> bool {
    NOTE_FENCE.with(|state| {
        state.borrow().as_ref().is_some_and(|checkout| {
            path.starts_with(checkout.root())
                && checkout.keeps_notes_out_of_code_requests()
                && aft_index::document_plane::is_note(path)
        })
    })
}

pub(super) fn code_note_send_guard<'a>(
    paths: impl Iterator<Item = &'a Path> + 'a,
) -> Option<aft_base::read_deny::SendGuard> {
    let checkout = NOTE_FENCE.with(|state| state.borrow().clone())?;
    paths
        .into_iter()
        .any(|path| path.starts_with(checkout.root()) && aft_index::document_plane::is_note(path))
        .then(|| {
            aft_base::read_deny::send_only_while(move || {
                !checkout.keeps_notes_out_of_code_requests()
            })
        })
}

pub(super) struct Restore(
    Option<Arc<Documents>>,
    Option<Arc<aft_index::data_layer::runtime::DataCheckout>>,
);

impl Drop for Restore {
    fn drop(&mut self) {
        ACTIVE.with(|state| state.replace(std::mem::take(&mut self.0)));
        NOTE_FENCE.with(|state| state.replace(self.1.take()));
    }
}

pub(super) struct Scope {
    pub(super) named: bool,
    documents: Option<Arc<Documents>>,
    project: PathBuf,
    has_pattern: bool,
    session: String,
    meaning: question::Reply,
    note_fence: Option<Arc<aft_index::data_layer::runtime::DataCheckout>>,
}

impl Scope {
    pub(super) fn collect(
        req: &RawRequest,
        ctx: &AppContext,
        project: &Path,
        query: &str,
        pattern: Option<&pattern_compile::CompiledPattern>,
    ) -> Result<Self, Response> {
        let file = folder_scope::file();
        let folder = folder_scope::folder();
        let named_document = file
            .as_deref()
            .and_then(|path| Format::candidate(path, ctx.config().documents_scans))
            .is_some();
        let mut scope = Self {
            named: named_document,
            documents: None,
            project: project.to_path_buf(),
            has_pattern: pattern.is_some(),
            session: req.session().to_owned(),
            meaning: question::Reply::default(),
            note_fence: None,
        };
        let named_note = file
            .as_deref()
            .is_some_and(aft_index::document_plane::is_note);
        if !named_document && !named_note && file.is_some() {
            return Ok(scope);
        }
        // A bounded walk of a whole disk or home folder would answer from
        // whichever part it reached first. The caller must name a folder there.
        if file.is_none()
            && folder.is_none()
            && ctx.root_too_broad()
            && project == grep_executor::project_root(ctx)
        {
            return Ok(scope);
        }
        let meaning = question::Request::for_checkout(ctx, project);
        scope.note_fence = meaning.as_ref().map(question::Request::note_fence);
        let notes = meaning.as_ref().is_some_and(question::Request::notes);
        scope.named |= named_note && notes;
        if file.is_some() && !scope.named {
            return Ok(scope);
        }
        let deadline = crate::commands::document::deadline();
        let started = std::time::Instant::now();
        let question = query;
        let query = rank::Query::new(query);
        let corpus = Mutex::new(rank::Corpus::new(&query));
        let pattern = pattern.map(|pattern| {
            PatternMatches::new(
                pattern,
                deadline,
                grep::store_cap(project, blocks::MAX_PUBLIC_TOP_K),
            )
        });
        let path = file
            .as_deref()
            .or(folder.as_deref())
            .or_else(|| {
                req.params["path"]
                    .as_str()
                    .filter(|path| !path.trim().is_empty())
                    .map(|_| project)
            })
            .map(|path| json!(path));
        let mut grep_scope = grep_executor::resolve_grep_scope(
            ctx,
            path.as_ref(),
            blocks::MAX_PUBLIC_TOP_K,
            &req.id,
            req.session(),
            &ctx.search_read_policy(WorkerSearchTool::AftSearch),
        )?;
        let params = GrepParams {
            include: Vec::new(),
            exclude: Vec::new(),
            max_results: blocks::MAX_PUBLIC_TOP_K,
            path_exclusion: crate::project_content::closes_cortexkit_data()
                .then_some(grep::closed_cortexkit_data_path),
        };
        // The scope resolved the name once more, and on Windows it spells a path
        // in another way than `file`. The scan compares with the scope's roots.
        let named_files = if scope.named {
            let roots = grep_scope.roots.iter();
            roots.map(|root| root.search_root.clone()).collect()
        } else {
            Vec::new()
        };
        let report = documents::scan_with_notes(
            ctx,
            &mut grep_scope,
            project,
            &Default::default(),
            &params,
            &named_files,
            &[],
            &Default::default(),
            deadline,
            false,
            grep::documents::stamp_path,
            grep::documents::stamp,
            grep::documents::read,
            |path, identity| {
                if pattern
                    .as_ref()
                    .is_some_and(|pattern| pattern.may_match(identity))
                {
                    return documents::FilterDecision::Read;
                }
                if let Some(totals) = query.absent_totals(path, identity) {
                    return documents::FilterDecision::Reject(totals);
                }
                if query.is_empty() {
                    documents::FilterDecision::Reject(Default::default())
                } else {
                    documents::FilterDecision::Read
                }
            },
            |path, text| {
                if let Some(pattern) = &pattern {
                    pattern.visit(path, text);
                }
                let part = query.scan(path, text, deadline);
                corpus.lock().add(part);
            },
            notes.then_some(|path: &Path, text: &str| {
                if let Some(pattern) = &pattern {
                    pattern.visit_note(path, text);
                }
                corpus.lock().add(query.scan_note(path, text, deadline));
            }),
        );
        if let Some(report) = report {
            let mut corpus = corpus.into_inner();
            corpus.add_absent(report.filtered_passages);
            let mut hits = corpus.ranked();
            // A named document in a Git checkout keeps the word-only order.
            let strict_tier = meaning.is_some() && exact_before_diversity(question, &query);
            if let Some(meaning) = meaning {
                (hits, scope.meaning) =
                    meaning.rank(ctx, question, hits, &report, deadline, started);
            }
            scope.documents = Some(Arc::new(Documents::new(
                hits,
                pattern,
                query.is_empty(),
                strict_tier,
                report,
            )));
        }
        // A text file can have a document extension. The reader's format
        // check, not the extension, determines whether text search skips it.
        scope.named &= scope.has_work();
        Ok(scope)
    }

    pub(super) fn enter(&self) -> Restore {
        Restore(
            ACTIVE.with(|state| state.replace(self.documents.clone())),
            NOTE_FENCE.with(|state| state.replace(self.note_fence.clone())),
        )
    }

    pub(super) fn has_work(&self) -> bool {
        self.documents
            .as_ref()
            .is_some_and(|documents| !documents.report.handled_paths.is_empty())
    }

    pub(super) fn disclose(&self, mut response: Response) -> Response {
        if let Some(documents) = self.documents.as_ref().filter(|_| response.success) {
            let complete = response.data["complete"] != false;
            grep::documents::disclose(&mut response.data, &documents.report, &self.project);
            if complete && response.data["complete"] == false {
                response.data["status"] = json!("partial");
            }
            if documents.report.incomplete_walk {
                crate::context::confinement::note_incomplete_floor_walk();
            }
            if documents.pattern_examined > 0 {
                response.data["document_pattern_matches"] = json!(documents.pattern_total);
            }
            if self.has_pattern && response.data["result_count"] == 0 {
                if let Some(note) = documents.report.omitted.note(false) {
                    grep::documents::append(&mut response.data, &note);
                }
            }
            self.meaning.attach(&mut response.data, &self.session);
        }
        response
    }

    pub(super) fn named_reply(
        &self,
        req: &RawRequest,
        query: &str,
        request: ValidatedPageRequest,
    ) -> Response {
        let response = if let Some(documents) = &self.documents {
            let page = documents.page::<()>([], |_| false, request);
            let rows = page
                .rows
                .iter()
                .filter_map(|row| match row {
                    Item::Document(index) => Some(documents.result(*index)),
                    Item::Text(()) => None,
                })
                .collect::<Vec<_>>();
            let (mut text, shown) = format_result_sections_counted(
                &rows,
                &self.project,
                None,
                snippet_bounds::SEARCH_MAX_OUTPUT_BYTES,
                TextualHits::Matches,
            );
            if text.is_empty() {
                text = "No matching document passages.".into();
            }
            let mut extras = serde_json::Map::new();
            extras.insert("rendered_results".into(), json!(shown));
            attach_envelope(
                &mut extras,
                rows.len(),
                page.total,
                documents.pattern_capped,
            );
            search_response(
                req,
                SearchResponseParts {
                    query,
                    interpreted_as: if query.is_empty() { "regex" } else { "hybrid" },
                    query_kind: "document",
                    semantic_status: "off",
                    status: "ready",
                    complete: !documents.pattern_capped,
                    text,
                    results: rows
                        .iter()
                        .map(|row| {
                            let mut value = result_to_json(row);
                            if req.params["pattern"].is_string() {
                                value["matched_by"] = json!(documents.matched_by(&row.file));
                            }
                            value
                        })
                        .collect(),
                    more_available: (request.interval_end() as usize) < page.total,
                    engine_capped: documents.pattern_capped,
                    fully_degraded: false,
                    warnings: Vec::new(),
                    extras,
                },
            )
        } else {
            Response::success(
                &req.id,
                json!({"results": [], "result_count": 0, "complete": true, "text": "No matching document passages."}),
            )
        };
        self.disclose(response)
    }

    pub(super) fn only_documents(
        &self,
        req: &RawRequest,
        query: &str,
        request: ValidatedPageRequest,
        refusal: &Response,
    ) -> Response {
        let mut response = self.named_reply(req, query, request);
        response.data["status"] = json!("partial");
        response.data["complete"] = json!(false);
        let reason = refusal.data["message"]
            .as_str()
            .unwrap_or("the text search could not run");
        let text = response.data["text"].as_str().unwrap_or_default();
        response.data["text"] = json!(format!("{text}\n\nText search unavailable: {reason}"));
        response
    }
}

impl Documents {
    fn new(
        mut hits: Vec<rank::Hit>,
        pattern: Option<PatternMatches<'_>>,
        pattern_only: bool,
        exact_before_diversity: bool,
        report: DocumentReport,
    ) -> Self {
        let prose_files = hits.iter().map(|hit| hit.file.clone()).collect();
        let (lines, pattern_total, pattern_examined) =
            pattern.map(PatternMatches::into_rows).unwrap_or_default();
        let pattern_capped = lines.len() < pattern_total;
        let mut pattern_files = BTreeMap::new();
        for line in &lines {
            pattern_files.entry(line.file.clone()).or_insert(line.line);
        }
        let passages_by_file =
            hits.iter()
                .fold(HashMap::<&Path, Vec<_>>::new(), |mut ranges, hit| {
                    ranges
                        .entry(&hit.file)
                        .or_default()
                        .push(hit.first_line..=hit.last_line);
                    ranges
                });
        let unmatched_lines = lines
            .into_iter()
            .filter(|line| {
                passages_by_file
                    .get(line.file.as_path())
                    .is_none_or(|ranges| !ranges.iter().any(|range| range.contains(&line.line)))
            })
            .map(|line| rank::Hit {
                file: line.file,
                first_line: line.line,
                last_line: line.line,
                place: line.place.unwrap_or_else(|| "document".into()),
                lines: vec![(line.line, line.line_text)],
                exact: pattern_only.then_some(rank::Exact::Window),
                score: 0.0,
                byte_offset: 0,
            })
            .collect::<Vec<_>>();
        hits.extend(unmatched_lines);
        Self {
            hits,
            pattern_files,
            prose_files,
            pattern_total,
            pattern_examined,
            pattern_capped,
            exact_before_diversity,
            report,
        }
    }

    pub(super) fn has_hits(&self) -> bool {
        !self.hits.is_empty()
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.report.handled_paths.contains(path)
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.report.handled_paths.iter()
    }

    pub(super) fn hit(&self, index: usize) -> &rank::Hit {
        &self.hits[index]
    }

    pub(super) fn matched_by(&self, path: &Path) -> &'static str {
        match (
            self.prose_files.contains(path),
            self.pattern_files.contains_key(path),
        ) {
            (true, true) => "both",
            (true, false) => "query",
            (false, _) => "pattern",
        }
    }

    pub(super) fn bounded(&self) -> bool {
        self.pattern_capped
            || self.report.pending > 0
            || self.report.unknown_pictures() > 0
            || self.report.excess > 0
            || self.report.incomplete_walk
            || !self.report.partly_searched.is_empty()
            || !self.report.failed.is_empty()
    }

    pub(super) fn pattern_summary(&self) -> split_query::PatternSummary {
        let mut summary = split_query::PatternSummary {
            files: self.pattern_files.len(),
            overlap: self
                .pattern_files
                .keys()
                .filter(|file| self.prose_files.contains(*file))
                .count(),
            mentions: self
                .pattern_files
                .iter()
                .map(|(path, line)| (path.clone(), *line))
                .collect(),
            ..Default::default()
        };
        summary.examination.capped = self.bounded();
        summary.examination.files_examined = self.pattern_examined;
        summary.examination.candidate_files = self.report.handled_paths.len() + self.report.excess;
        summary
    }

    pub(super) fn result(&self, index: usize) -> HybridResult {
        let hit = self.hit(index);
        let snippet = hit
            .lines
            .iter()
            .map(|(line, text)| format!("{line}: {text}"))
            .collect::<Vec<_>>()
            .join("\n");
        HybridResult {
            file: hit.file.clone(),
            name: hit
                .file
                .file_stem()
                .and_then(|part| part.to_str())
                .unwrap_or_default()
                .into(),
            kind: SymbolKind::FileSummary,
            start_line: hit.first_line.saturating_sub(1),
            end_line: hit.last_line.saturating_sub(1),
            exported: false,
            score: hit.score,
            source: "document",
            semantic_score: None,
            lexical_score: None,
            hybrid_boosted: false,
            exact: hit.exact.is_some(),
            textual_evidence: hit.exact.is_some(),
            document_place: Some(hit.place.clone()),
            fusion_score: 0.0,
            snippet,
        }
    }
}

pub(super) enum Item<T> {
    Text(T),
    Document(usize),
}

pub(super) struct Page<T> {
    pub(super) rows: Vec<Item<T>>,
    pub(super) total: usize,
}

pub(super) struct RankedPage {
    documents: Arc<Documents>,
    slots: Vec<Item<usize>>,
    pub(super) total: usize,
}

impl RankedPage {
    pub(super) fn select(
        reply: &mut blocks::BlockReply,
        request: ValidatedPageRequest,
    ) -> Option<Self> {
        let documents = active().filter(|documents| documents.has_hits())?;
        let page = documents.page(
            reply.canonical_list.entries(),
            |row| row.result.evidence.tier == EvidenceTier::Exact,
            request,
        );
        reply.page.clear();
        let slots = page
            .rows
            .into_iter()
            .map(|row| match row {
                Item::Text(row) => {
                    reply.page.push(row.clone());
                    Item::Text(row.r3_order_index)
                }
                Item::Document(index) => Item::Document(index),
            })
            .collect();
        Some(Self {
            documents,
            slots,
            total: page.total,
        })
    }

    pub(super) fn merge(
        &self,
        reply: &blocks::BlockReply,
        results: Vec<HybridResult>,
    ) -> Vec<HybridResult> {
        let mut text = reply
            .page
            .iter()
            .map(|row| row.r3_order_index)
            .zip(results)
            .collect::<HashMap<_, _>>();
        self.slots
            .iter()
            .filter_map(|row| match *row {
                Item::Text(index) => text.remove(&index),
                Item::Document(index) => Some(self.documents.result(index)),
            })
            .collect()
    }
}

impl Documents {
    pub(super) fn page<T>(
        &self,
        text: impl IntoIterator<Item = T>,
        exact: impl Fn(&T) -> bool,
        request: ValidatedPageRequest,
    ) -> Page<T> {
        let (text_exact, text_other): (VecDeque<_>, VecDeque<_>) =
            text.into_iter().partition(exact);
        let (doc_exact, doc_other): (VecDeque<_>, VecDeque<_>) = self
            .hits
            .iter()
            .enumerate()
            .partition(|(_, hit)| hit.exact.is_some());
        let positions = Cell::new(0);
        let mut counts = HashMap::new();
        let mut rows = Vec::new();
        let mut held = VecDeque::new();
        let mut push = |item: Item<T>| {
            let position = positions.get();
            if position >= request.offset() && position < request.interval_end() as usize {
                rows.push(item);
            }
            positions.set(position + 1);
        };
        for (tier, (mut text, mut documents)) in [(text_exact, doc_exact), (text_other, doc_other)]
            .into_iter()
            .enumerate()
        {
            while !text.is_empty() || !documents.is_empty() {
                if let Some(item) = text.pop_front() {
                    push(Item::Text(item));
                }
                while let Some((index, hit)) = documents.pop_front() {
                    let count = counts.entry(hit.file.as_path()).or_insert(0);
                    if *count >= MAX_HEAD_PASSAGES_PER_FILE && positions.get() < DIVERSE_HEAD_LENGTH
                    {
                        held.push_back(index);
                    } else {
                        *count += 1;
                        push(Item::Document(index));
                        break;
                    }
                }
                if positions.get() >= DIVERSE_HEAD_LENGTH {
                    for index in held.drain(..) {
                        push(Item::Document(index));
                    }
                }
            }
            if tier == 0 && self.exact_before_diversity {
                for index in held.drain(..) {
                    *counts.entry(self.hits[index].file.as_path()).or_insert(0) += 1;
                    push(Item::Document(index));
                }
            }
        }
        // With fewer than ten results there is no head to keep diverse.
        for index in held {
            push(Item::Document(index));
        }
        Page {
            rows,
            total: positions.get(),
        }
    }
}

fn exact_before_diversity(question: &str, query: &rank::Query) -> bool {
    query.word_count() >= 2 || super::rerank::is_whole_quoted(question)
}

pub(super) fn attach_envelope(
    extras: &mut serde_json::Map<String, Value>,
    shown: usize,
    total: usize,
    bounded: bool,
) {
    use crate::list_surfaces::search;
    let envelope = page_envelope(shown, total, bounded);
    search::attach_projected_search_envelope(extras, &envelope);
}

pub(super) fn page_envelope(shown: usize, total: usize, bounded: bool) -> ListEnvelope {
    use crate::list_surfaces::search;
    ListEnvelope::new(
        shown,
        if bounded {
            Total::AtLeast(total)
        } else {
            Total::Exact(total)
        },
        search::SEARCH_UNIT,
        if bounded {
            vec![Reason::Cap]
        } else if shown < total {
            vec![Reason::Cap]
        } else {
            vec![]
        },
        search::SEARCH_NARROW,
    )
}

pub(super) fn push_row(
    out: &mut snippet_bounds::BudgetedText,
    file: &str,
    row: &HybridResult,
    place: &str,
    index: usize,
) -> bool {
    let separator = if out.is_empty() { "" } else { "\n\n" };
    let file = aft_base::windows_path::display_path_text(Path::new(file));
    let start = display_line_number(row.start_line);
    let end = display_line_number(row.end_line);
    let lines = if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    };
    out.push(&format!("{separator}{file}:{lines} [{place}]"))
        && (row.snippet.is_empty() || snippet_bounds::push_snippet_lines(out, index, &row.snippet))
}

pub(super) fn row_json(row: &HybridResult, place: &str) -> Value {
    let mut value = json!({
        "file": row.file, "name": row.name, "kind": "DocumentPassage",
        "start_line": display_line_number(row.start_line),
        "end_line": display_line_number(row.end_line),
        "location": "line range", "place": place,
        "score": row.score, "source": "document", "lane": "document", "exact": row.exact,
    });
    snippet_bounds::set_structured_snippet(&mut value, &row.snippet);
    value
}

pub(super) struct GrepPage {
    pub(super) text: String,
    pub(super) results: Vec<Value>,
    pub(super) total: usize,
    pub(super) shown: usize,
}

/// One result from ordinary text files: a single matching line, or a file with
/// all the lines that are listed for it.
pub(super) struct TextRow<'a> {
    pub(super) lines: &'a [GrepMatch],
    /// Matching lines of the file that aren't listed.
    pub(super) more_in_file: usize,
    pub(super) value: Value,
}

impl<'a> TextRow<'a> {
    pub(super) fn line(line: &'a GrepMatch, value: Value) -> Self {
        Self {
            lines: std::slice::from_ref(line),
            more_in_file: 0,
            value,
        }
    }

    fn push(&self, out: &mut snippet_bounds::BudgetedText, project: &Path, index: usize) -> bool {
        let first = &self.lines[0];
        let file = first.file.strip_prefix(project).unwrap_or(&first.file);
        let file = aft_base::windows_path::display_path_text(file);
        let separator = if out.is_empty() { "" } else { "\n\n" };
        if self.lines.len() == 1 && self.more_in_file == 0 {
            return out.push(&format!("{separator}{file}:{}", first.line))
                && snippet_bounds::push_snippet_lines(out, index, &first.line_text);
        }
        let mut listed = self
            .lines
            .iter()
            .map(|line| format!("{}: {}", line.line, line.line_text.trim_end()))
            .collect::<Vec<_>>();
        if self.more_in_file > 0 {
            listed.push(format!("+{} more in this file", self.more_in_file));
        }
        out.push(&format!("{separator}{file}"))
            && snippet_bounds::push_snippet_lines(out, index, &listed.join("\n"))
    }
}

impl GrepPage {
    /// The page of a pattern search. Its rows can be cut by the page or the text
    /// budget, so the count of matching files and lines stands under them.
    pub(super) fn pattern_text(
        &self,
        ranked_files: Option<usize>,
        summary: &GrepResult,
        interpreted_as: &str,
    ) -> String {
        let mut text = self.text.clone();
        if ranked_files.is_some_and(|files| files > 0) {
            text.push_str("\n\nBesides documents, ");
            text.push_str(&regex_route::ranked_count_line(summary));
        }
        text.push_str(&format!("\n[interpreted_as: {interpreted_as}]"));
        text
    }

    pub(super) fn build(
        request: ValidatedPageRequest,
        matches: &[GrepMatch],
        ranked: Option<&[regex_route::RankedFile]>,
        project: &Path,
        source: &'static str,
    ) -> Option<Self> {
        active().filter(|documents| documents.has_hits())?;
        let text_hits: Vec<_> = match ranked {
            Some(ranked) => ranked
                .iter()
                .map(|file| (file.lines.as_slice(), Some(file)))
                .collect(),
            None => matches
                .iter()
                .map(|line| (std::slice::from_ref(line), None))
                .collect(),
        };
        Self::from_text(
            request,
            text_hits,
            |_| true,
            project,
            |(lines, ranked)| TextRow {
                lines,
                more_in_file: ranked.map_or(0, |file| file.more_in_file),
                value: ranked.map_or_else(
                    || grep_match_to_json(&lines[0], source),
                    |file| ranked_file_to_json(file, source),
                ),
            },
        )
    }

    pub(super) fn from_text<'a, T>(
        request: ValidatedPageRequest,
        rows: impl IntoIterator<Item = T>,
        exact: impl Fn(&T) -> bool,
        project: &Path,
        render: impl Fn(T) -> TextRow<'a>,
    ) -> Option<Self> {
        let documents = active().filter(|documents| documents.has_hits())?;
        let page = documents.page(rows, exact, request);
        let mut out = snippet_bounds::BudgetedText::new(snippet_bounds::SEARCH_MAX_OUTPUT_BYTES);
        let mut results = Vec::new();
        let mut shown = 0;
        for (index, item) in page.rows.into_iter().enumerate() {
            let (value, printed) = match item {
                Item::Text(item) => {
                    let row = render(item);
                    let printed = row.push(&mut out, project, index);
                    (row.value, printed)
                }
                Item::Document(id) => {
                    let row = documents.result(id);
                    let file = row.file.strip_prefix(project).unwrap_or(&row.file);
                    let place = row.document_place.as_deref().unwrap_or("document");
                    let printed = push_row(&mut out, &file.to_string_lossy(), &row, place, index);
                    (row_json(&row, place), printed)
                }
            };
            results.push(value);
            shown += usize::from(printed);
        }
        Some(Self {
            text: out.into_string(),
            results,
            total: page.total,
            shown,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document_request(path: &Path) -> (AppContext, RawRequest) {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: path.parent().map(Path::to_path_buf),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(json!({
            "id": "document-search", "command": "semantic_search", "path": path, "query": "lease"
        }))
        .unwrap();
        (ctx, req)
    }

    #[test]
    fn one_document_shows_all_its_passages_and_several_share_the_first_ten() {
        let passages = |files: &[(&str, usize)]| Documents {
            hits: files
                .iter()
                .flat_map(|&(file, count)| {
                    (0..count).map(move |index| rank::Hit {
                        file: file.into(),
                        first_line: index as u32 + 1,
                        last_line: index as u32 + 1,
                        place: "document".into(),
                        lines: Vec::new(),
                        exact: None,
                        score: 1.0,
                        byte_offset: index,
                    })
                })
                .collect(),
            pattern_files: BTreeMap::new(),
            prose_files: HashSet::new(),
            pattern_total: 0,
            pattern_examined: 0,
            pattern_capped: false,
            exact_before_diversity: false,
            report: DocumentReport::default(),
        };
        let order = |documents: &Documents| -> Vec<(String, u32)> {
            let request =
                paging::parse_public_page_request(&json!({"query": "lease", "top_k": 20})).unwrap();
            let page = documents.page::<()>([], |_| false, request);
            assert_eq!(page.total, documents.hits.len());
            page.rows
                .iter()
                .map(|row| match row {
                    Item::Document(index) => {
                        let hit = documents.hit(*index);
                        (hit.file.display().to_string(), hit.first_line)
                    }
                    Item::Text(()) => unreachable!(),
                })
                .collect()
        };
        let one = order(&passages(&[("lease.pdf", 7)]));
        assert_eq!(one.len(), 7);
        assert!(one.iter().map(|row| row.1).eq(1..=7));
        let several = order(&passages(&[("a.pdf", 5), ("b.pdf", 2)]));
        assert_eq!(several.len(), 7);
        assert_eq!(several[3].0, "b.pdf");
        assert_eq!(several[5], ("a.pdf".to_owned(), 4));
    }

    fn document_tiers(question: &str) -> Vec<u32> {
        let hits = (1..=6)
            .map(|line| rank::Hit {
                file: match line {
                    1..=4 => "lease.pdf",
                    _ => "terms.pdf",
                }
                .into(),
                first_line: line,
                last_line: line,
                place: "page 1".into(),
                lines: Vec::new(),
                exact: (line < 6).then_some(rank::Exact::Phrase),
                score: 1.0,
                byte_offset: line as usize,
            })
            .collect();
        let query = rank::Query::new(question);
        let documents = Documents::new(
            hits,
            None,
            false,
            exact_before_diversity(question, &query),
            DocumentReport::default(),
        );
        let page =
            paging::parse_public_page_request(&json!({"query": question, "top_k": 20})).unwrap();
        documents
            .page::<()>([], |_| false, page)
            .rows
            .into_iter()
            .map(|row| match row {
                Item::Document(index) => documents.hit(index).first_line,
                Item::Text(()) => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn document_tiers_a_multiword_question_keeps_every_exact_passage_first() {
        assert_eq!(document_tiers("lease notice"), vec![1, 2, 3, 5, 4, 6]);
    }

    #[test]
    fn document_tiers_one_word_lets_a_diverse_nonexact_result_overtake() {
        assert_eq!(document_tiers("lease"), vec![1, 2, 3, 5, 6, 4]);
    }

    #[test]
    fn document_tiers_one_quoted_word_keeps_every_exact_passage_first() {
        assert_eq!(document_tiers("\"lease\""), vec![1, 2, 3, 5, 4, 6]);
    }

    #[test]
    fn document_search_never_opens_a_cloud_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let file = root.join("cloud.docx");
        std::fs::write(&file, b"PK\x03\x04lease").unwrap();
        let (ctx, req) = document_request(&file);
        let _cloud = aft_base::cloud_files::test_support::mark_cloud_only(&file);
        let opens = crate::project_content::Probe::new(&root);
        let response = handle_semantic_search(&req, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["cloud_only"]["count"], 1, "{response:?}");
        assert_eq!(response.data["complete"], false);
        assert!(!opens.paths().contains(&file));
    }

    #[test]
    fn document_search_names_a_document_not_started_before_the_deadline() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(dir.path());
        let file = root.join("lease.docx");
        std::fs::write(&file, b"PK\x03\x04lease").unwrap();
        let (ctx, req) = document_request(&file);
        let opens = crate::project_content::Probe::new(&root);
        let response = aft_base::work_deadline::run_with_late_result(
            Instant::now() + Duration::from_millis(80),
            || handle_semantic_search(&req, &ctx),
            |_| true,
        )
        .unwrap();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["documents_pending"], 1, "{response:?}");
        assert_eq!(response.data["complete"], false);
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .contains("1 document is still being read; ask again in a moment."));
        assert!(!opens.paths().contains(&file));
    }
}
