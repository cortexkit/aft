//! Query fan-out for parent folder sessions: each request reads the warm
//! child planes the worker installed, merges their answers under the parent
//! root, and names every child (or area outside the children) it could not
//! answer for.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::data_layer::host::IndexHost;
use crate::data_layer::read_fence::read_deny;
use crate::data_layer::text_scope::CandidatePlan;
use crate::grep_executor::{GrepExecutionPhaseTimings, GrepParams, GrepScope};
use crate::path_identity::normalize_path;
use crate::pattern_compile::CompiledPattern;
use crate::search_index::{
    GrepMatch, GrepQueryPhaseTimings, GrepResult, IndexStatus, PathFilters, SearchIndexSnapshot,
};

use super::parent_session::{display_relative, Child, Coverage, Discovery, ParentView, Plane};

const DISCOVERY_ENTRY_LIMIT_REASON: &str = "AFT stopped looking for repositories here after 20,000 entries, so some repositories in this folder were not searched.";
const OUTSIDE_REASON: &str =
    "holds files outside every child repository; a parent folder searches only its repositories";
const OUTSIDE_LIMIT_REASON: &str = "holds more files outside every child repository than AFT lists; a parent folder searches only its repositories";
const DISCOVERING: &str = "parent_discovering";
const UNCHECKED: &str = "parent_unchecked_path";
const UNCHECKED_REASON: &str =
    "AFT is still checking this path for new repositories, so any in it were not searched yet.";

/// Named gaps collected while answering one request, deduplicated.
#[derive(Default)]
#[doc(hidden)]
pub struct Gaps(Vec<Value>);

impl Gaps {
    #[doc(hidden)]
    pub fn push(&mut self, kind: &str, path: String, reason: String) {
        let gap = json!({"kind": kind, "path": path, "reason": reason});
        if !self.0.contains(&gap) {
            self.0.push(gap);
        }
    }

    /// Records that `child` cannot answer this request, and why.
    #[doc(hidden)]
    pub fn child(&mut self, child: &Child, reason: String) {
        self.push("parent_child_unavailable", child.display(), reason);
    }

    /// Children, skipped children and outside paths a search of `scope`
    /// covers but cannot reach, beyond the per-child plane gaps. `coverage`
    /// was read before the children that answered.
    #[doc(hidden)]
    pub fn scope(&mut self, coverage: &Coverage, scope: &Path) {
        let Some(discovery) = &coverage.discovery else {
            self.discovering();
            return;
        };
        let checked = !self.unchecked(coverage, scope);
        self.settled_scope(discovery, scope, checked);
    }

    /// Names the paths in `scope` that no walk has looked at since they
    /// changed. True when `scope` itself lies in one of them, so it may be, or
    /// be part of, a repository that is not known yet.
    #[doc(hidden)]
    pub fn unchecked(&mut self, coverage: &Coverage, scope: &Path) -> bool {
        let Some(discovery) = &coverage.discovery else {
            return false;
        };
        if in_repository(discovery, scope) {
            return false;
        }
        let mut in_unchecked = false;
        for path in &coverage.unchecked {
            let inside = scope.starts_with(path);
            if !(inside || path.starts_with(scope))
                || is_closed(path)
                // The gap for the outside entry already covers this path.
                || !inside && discovery.outside.iter().any(|entry| path.starts_with(entry))
            {
                continue;
            }
            in_unchecked |= inside;
            self.push(
                UNCHECKED,
                display_relative(&discovery.root, path),
                UNCHECKED_REASON.to_string(),
            );
        }
        in_unchecked
    }

    #[doc(hidden)]
    pub fn discovery_scope(&mut self, discovery: &Discovery, scope: &Path) {
        self.settled_scope(discovery, scope, true);
    }

    /// The gaps `discovery` knows of in `scope`. `checked` is false when
    /// `scope` changed since that walk, so it cannot be called outside.
    fn settled_scope(&mut self, discovery: &Discovery, scope: &Path, checked: bool) {
        if discovery.entry_limit_reached && !in_repository(discovery, scope) {
            self.push(
                "parent_discovery_entry_limit",
                display_relative(&discovery.root, scope),
                DISCOVERY_ENTRY_LIMIT_REASON.to_string(),
            );
        }
        let in_scope =
            |path: &Path| !is_closed(path) && (path.starts_with(scope) || scope.starts_with(path));
        let skipped = discovery
            .skipped
            .iter()
            .filter(|path| in_scope(path))
            .map(|path| display_relative(&discovery.root, path))
            .collect::<Vec<_>>();
        if !skipped.is_empty() {
            self.push(
                "parent_children_over_cap",
                display_relative(&discovery.root, scope),
                if crate::project_content::intersects_closed_cortexkit_data(scope)
                    || discovery.skipped.iter().any(|path| read_deny::holds(path))
                {
                    format!(
                        "Child repositories beyond the discovery cap were not searched: {}",
                        skipped.join(", ")
                    )
                } else {
                    format!(
                        "{} child repositories beyond the {}-repository cap were not searched: {}",
                        skipped.len(),
                        discovery.children.len(),
                        skipped.join(", ")
                    )
                },
            );
        }
        let mut named = false;
        for outside in discovery.outside.iter().filter(|path| in_scope(path)) {
            named = true;
            self.outside(discovery, outside, OUTSIDE_REASON);
        }
        if in_repository(discovery, scope) {
            return;
        }
        let holds_repository = discovery
            .children
            .iter()
            .chain(&discovery.skipped)
            .any(|child| child.starts_with(scope));
        if holds_repository {
            // The walk stopped naming entries, so `scope` may hold one that
            // `outside` leaves out.
            if discovery.outside_limit_reached && (!named || scope == discovery.root) {
                self.outside(discovery, &discovery.root, OUTSIDE_LIMIT_REASON);
            }
        } else if checked
            && !named
            && !discovery.entry_limit_reached
            && !is_closed(scope)
            && scope.symlink_metadata().is_ok()
        {
            // No child answers any part of this path. The walk leaves some
            // paths out of `outside`, such as hidden folders.
            self.outside(discovery, scope, OUTSIDE_REASON);
        }
    }

    fn outside(&mut self, discovery: &Discovery, path: &Path, reason: &str) {
        self.push(
            "outside_child_repositories",
            display_relative(&discovery.root, path),
            reason.to_string(),
        );
    }

    /// The worker has not finished finding the child repositories yet.
    pub(crate) fn discovering(&mut self) {
        self.push(
            DISCOVERING,
            ".".into(),
            "still discovering child repositories; their answers are not included yet".into(),
        );
    }

    #[doc(hidden)]
    pub fn into_values(self) -> Vec<Value> {
        self.0
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Whether the call on this thread may not hear of `path`.
fn is_closed(path: &Path) -> bool {
    crate::project_content::is_in_closed_cortexkit_data(path) || read_deny::holds(path)
}

/// Whether `path` lies in a repository `discovery` found, served or not.
fn in_repository(discovery: &Discovery, path: &Path) -> bool {
    discovery
        .children
        .iter()
        .chain(&discovery.skipped)
        .any(|child| path.starts_with(child))
}

/// True when `gaps` name a place whose repositories are not known yet, so
/// there may be indexes this request did not reach.
#[doc(hidden)]
pub fn still_looking(gaps: &[Value]) -> bool {
    gaps.iter()
        .any(|gap| gap["kind"] == DISCOVERING || gap["kind"] == UNCHECKED)
}

/// Marks `body` incomplete and lists `gaps` in its `gaps` field and text.
#[doc(hidden)]
pub fn attach_gaps(body: &mut Value, gaps: Vec<Value>) {
    attach_gaps_in_order(body, gaps, false);
}

/// Search gaps precede the counts: an unsearched child is not a negative result.
#[doc(hidden)]
pub fn attach_search_gaps(body: &mut Value, gaps: Vec<Value>) {
    attach_gaps_in_order(body, gaps, true);
}

fn attach_gaps_in_order(body: &mut Value, gaps: Vec<Value>, first: bool) {
    if gaps.is_empty() {
        return;
    }
    let lines = gaps
        .iter()
        .map(|gap| {
            format!(
                "- {}: {}",
                gap["path"].as_str().unwrap_or("."),
                gap["reason"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(object) = body.as_object_mut() {
        object.insert("complete".into(), Value::Bool(false));
        let entry = object
            .entry("gaps")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(existing) = entry.as_array_mut() {
            for gap in gaps {
                if !existing.contains(&gap) {
                    existing.push(gap);
                }
            }
        }
        if let Some(Value::String(text)) = object.get_mut("text") {
            let note = format!("(Parent folder: not covered by this answer:\n{lines})");
            if first {
                *text = format!("{note}\n\n{text}");
            } else {
                text.push_str(&format!("\n\n{note}"));
            }
        }
    }
}

/// True once discovery finished; otherwise records the discovering gap.
#[doc(hidden)]
pub fn discovered(coverage: &Coverage, gaps: &mut Gaps) -> bool {
    if coverage.discovery.is_some() {
        return true;
    }
    gaps.discovering();
    false
}

/// Children whose checkout overlaps `scope`: inside it, or containing it.
fn overlapping(session: &dyn ParentView, scope: &Path) -> Vec<Arc<Child>> {
    session
        .children()
        .into_iter()
        .filter(|child| child.root.starts_with(scope) || scope.starts_with(&child.root))
        .filter(|child| {
            !crate::project_content::is_in_closed_cortexkit_data(&child.root)
                && !read_deny::leaves_out(&child.root)
        })
        .collect()
}

/// One child's text index as grep and glob read it: the child's checkout in
/// the index store, scoped to the part of the search root inside the child.
enum ChildText {
    Data(crate::data_layer::text_scope::ViewScope),
    Loading,
}

impl ChildText {
    /// Whether the child holds any file under `search_root`.
    fn has_files(&self, search_root: &Path) -> bool {
        let _ = search_root;
        match self {
            Self::Data(scope) => scope.has_files(),
            Self::Loading => true,
        }
    }

    /// Whether the child holds any file under `search_root` that passes
    /// `filters`, which match paths relative to the child's root.
    fn has_files_matching(&self, search_root: &Path, filters: &PathFilters) -> bool {
        let _ = search_root;
        match self {
            Self::Data(scope) => scope.has_files_matching(filters),
            Self::Loading => unreachable!("loading children use the bounded walk"),
        }
    }

    /// A snapshot holding every file of the child that may match the
    /// planned pattern.
    fn candidates(&self, plan: &CandidatePlan<'_>) -> Result<Cow<'_, SearchIndexSnapshot>, String> {
        match self {
            Self::Data(scope) => scope
                .candidates_for(plan)
                .map(Cow::Owned)
                .map_err(|error| error.to_string()),
            Self::Loading => unreachable!("loading children use the bounded walk"),
        }
    }

    /// A snapshot listing the child's files, for glob.
    fn listing(&self) -> Cow<'_, SearchIndexSnapshot> {
        match self {
            Self::Data(scope) => Cow::Owned(scope.listing()),
            Self::Loading => unreachable!("loading children use the bounded walk"),
        }
    }
}

/// Each child overlapping `search_root`, with its text index (the child's
/// own checkout in the index store) or the reason it cannot answer.
fn child_texts(
    ctx: &impl IndexHost,
    session: &dyn ParentView,
    search_root: &Path,
) -> Vec<(Arc<Child>, Result<ChildText, String>)> {
    let children = overlapping(session, search_root);
    // A plane the user turned off is a named gap for every child.
    if !session.planes().trigram {
        return children
            .into_iter()
            .map(|child| (child, Err("trigram: the trigram index is off".to_string())))
            .collect();
    }
    let roots = children
        .iter()
        .map(|child| child.root.as_path())
        .collect::<Vec<_>>();
    let planes = crate::data_layer::parent::text_planes(ctx, session.root(), &roots);
    children
        .into_iter()
        .zip(planes)
        .filter_map(|(child, plane)| {
            let text = match plane {
                Plane::Ready(source) => {
                    // The whole child when the search root holds it.
                    let scope = if search_root.starts_with(&child.root) {
                        search_root
                    } else {
                        child.root.as_path()
                    };
                    Ok(ChildText::Data(
                        crate::data_layer::text_scope::ViewScope::for_source(&source, scope)?,
                    ))
                }
                Plane::Loading => Ok(ChildText::Loading),
                plane => Err(plane.gap_reason("trigram")?),
            };
            Some((child, text))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// grep and glob
// ---------------------------------------------------------------------------

/// Bytes that the answers of child repositories may hold together while they
/// wait for the ones before them to be merged. A reply that keeps all of its
/// 100,000 rows takes about 40 MiB with lines of ordinary length.
const WAITING_ANSWER_BYTES: usize = 64 * 1024 * 1024;

fn waiting_answer_bytes(root: &Path) -> usize {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(limit) = held_answers_for_test::byte_limit(root) {
        return limit;
    }
    let _ = root;
    WAITING_ANSWER_BYTES
}

/// How long all the sources of a parent grep may take together.
fn scan_budget(root: &Path) -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(budget) = held_answers_for_test::scan_budget(root) {
        return budget;
    }
    let _ = root;
    crate::search_index::INDEXED_GREP_SCAN_BUDGET
}

#[cfg(any(test, feature = "test-support"))]
fn row_bytes(row: &GrepMatch) -> usize {
    std::mem::size_of_val(row)
        + row.file.as_os_str().len()
        + row.line_text.capacity()
        + row.match_text.capacity()
}

#[cfg(any(test, feature = "test-support"))]
fn answer_bytes(rows: &[GrepMatch]) -> usize {
    rows.iter().map(row_bytes).sum()
}

/// A child's answer from the searches that run side by side.
struct ChildAnswer<'a> {
    has_files: bool,
    result: GrepResult,
    /// What to search again when the waiting pool could not hold more rows.
    unfinished: Option<Cow<'a, SearchIndexSnapshot>>,
    timings: GrepQueryPhaseTimings,
}

#[derive(Clone, Copy)]
struct AnswerRoom {
    rows: usize,
    bytes: usize,
}

impl AnswerRoom {
    /// Borrow only unreserved room. Each sibling can still use its own share.
    fn admit(&mut self, shared: &std::sync::Mutex<Self>, bytes: usize) -> bool {
        if self.rows > 0 && self.bytes >= bytes {
            self.rows -= 1;
            self.bytes -= bytes;
            return true;
        }
        let rows_needed = usize::from(self.rows == 0);
        let bytes_needed = bytes.saturating_sub(self.bytes);
        let mut free = shared.lock().unwrap();
        if free.rows < rows_needed || free.bytes < bytes_needed {
            return false;
        }
        free.rows -= rows_needed;
        free.bytes -= bytes_needed;
        self.rows = self.rows.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes);
        true
    }

    fn release_unused(self, shared: &std::sync::Mutex<Self>) {
        let mut free = shared.lock().unwrap();
        free.rows += self.rows;
        free.bytes += self.bytes;
    }
}

fn add_query_timings(phases: &mut GrepExecutionPhaseTimings, timings: GrepQueryPhaseTimings) {
    phases.query.trigram_lookup += timings.trigram_lookup;
    phases.query.pread_verify += timings.pread_verify;
    phases.query.candidate_count += timings.candidate_count;
    phases.query.bytes_verified += timings.bytes_verified;
}

fn use_replayed_answer(first: &mut GrepResult, mut replay: GrepResult) {
    // The replay reads today's files, which may have changed since the first
    // search. Only an incomplete replay needs the rows already in hand.
    if !replay.scan_deadline_reached
        && !replay.engine_capped
        && !replay.index_sources_unavailable
        && replay.index_read_gaps.is_empty()
        && replay.missing_on_disk == 0
    {
        *first = replay;
        return;
    }
    let rows = first
        .matches
        .iter()
        .map(|row| (row.file.as_path(), row.line))
        .collect::<HashSet<_>>();
    replay
        .matches
        .retain(|row| !rows.contains(&(row.file.as_path(), row.line)));
    first.matches.append(&mut replay.matches);
    std::mem::swap(&mut first.matches, &mut replay.matches);
    replay.file_kinds.extend(first.file_kinds.drain());
    replay.total_matches = replay
        .total_matches
        .max(first.total_matches)
        .max(replay.matches.len());
    replay.files_searched = replay.files_searched.max(first.files_searched);
    replay.files_with_matches = replay.files_with_matches.max(first.files_with_matches);
    *first = replay;
}

/// A child's search has finished and its rows are in memory.
fn note_answer_found(root: &Path, result: &GrepResult) {
    #[cfg(any(test, feature = "test-support"))]
    held_answers_for_test::found(root, result.matches.len(), answer_bytes(&result.matches));
    let _ = (root, result);
}

/// Rows of a child are merged into the reply, or given up.
fn note_rows_gone(root: &Path, rows: &[GrepMatch]) {
    #[cfg(any(test, feature = "test-support"))]
    held_answers_for_test::gone(root, rows.len(), answer_bytes(rows));
    let _ = (root, rows);
}

/// The searches that ran side by side have all ended.
fn note_first_searches_done(root: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    held_answers_for_test::first_searches_done(root);
    let _ = root;
}

/// Rows and bytes that the answers of child repositories hold between the end
/// of their search and their merge, by parent folder.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod held_answers_for_test {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    #[derive(Clone, Copy, Debug, Default)]
    pub struct Held {
        rows: usize,
        bytes: usize,
        pub most_rows: usize,
        pub most_bytes: usize,
        pub searches: usize,
    }

    static HELD: OnceLock<Mutex<HashMap<PathBuf, Held>>> = OnceLock::new();
    static BYTE_LIMITS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    static SCAN_BUDGETS: OnceLock<Mutex<HashMap<PathBuf, Duration>>> = OnceLock::new();
    type Hook = Box<dyn FnOnce() + Send>;
    static BEFORE_SECOND_SEARCHES: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();

    pub(super) fn found(root: &Path, rows: usize, bytes: usize) {
        let mut held = HELD.get_or_init(Default::default).lock().unwrap();
        let held = held.entry(root.to_path_buf()).or_default();
        held.searches += 1;
        held.rows += rows;
        held.bytes += bytes;
        held.most_rows = held.most_rows.max(held.rows);
        held.most_bytes = held.most_bytes.max(held.bytes);
    }

    pub(super) fn gone(root: &Path, rows: usize, bytes: usize) {
        let mut held = HELD.get_or_init(Default::default).lock().unwrap();
        let held = held.entry(root.to_path_buf()).or_default();
        held.rows -= rows;
        held.bytes -= bytes;
    }

    /// The counts since the last call for `root`.
    pub fn take(root: &Path) -> Held {
        let mut held = HELD.get_or_init(Default::default).lock().unwrap();
        held.remove(root).unwrap_or_default()
    }

    /// Lets the waiting answers of the parent folder `root` hold `bytes`.
    pub fn set_byte_limit(root: &Path, bytes: usize) {
        let mut limits = BYTE_LIMITS.get_or_init(Default::default).lock().unwrap();
        limits.insert(root.to_path_buf(), bytes);
    }

    pub(super) fn byte_limit(root: &Path) -> Option<usize> {
        let limits = BYTE_LIMITS.get_or_init(Default::default).lock().unwrap();
        limits.get(root).copied()
    }

    /// Gives the searches of the parent folder `root` this much time.
    pub fn set_scan_budget(root: &Path, budget: Duration) {
        let mut budgets = SCAN_BUDGETS.get_or_init(Default::default).lock().unwrap();
        budgets.insert(root.to_path_buf(), budget);
    }

    pub(super) fn scan_budget(root: &Path) -> Option<Duration> {
        let budgets = SCAN_BUDGETS.get_or_init(Default::default).lock().unwrap();
        budgets.get(root).copied()
    }

    /// Runs `hook` once, when the next grep in the parent folder `root` has
    /// searched its repositories side by side and none a second time.
    pub fn before_second_searches(root: &Path, hook: impl FnOnce() + Send + 'static) {
        let hooks = BEFORE_SECOND_SEARCHES.get_or_init(Default::default);
        hooks
            .lock()
            .unwrap()
            .insert(root.to_path_buf(), Box::new(hook));
    }

    pub(super) fn first_searches_done(root: &Path) {
        let hooks = BEFORE_SECOND_SEARCHES.get_or_init(Default::default);
        let hook = hooks.lock().unwrap().remove(root);
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// The parent session's grep: every directory root is answered from the
/// warm trigram snapshots of the children it overlaps, walking children whose
/// indexes are still building. Explicit files and
/// roots outside the parent folder keep the ordinary executor, which reads
/// them directly. The runtime supplies the parent session's published view.
#[doc(hidden)]
pub fn grep_fan_out(
    ctx: &impl IndexHost,
    session: &dyn ParentView,
    pattern: &CompiledPattern,
    scope: &GrepScope,
    params: &GrepParams,
    filters: &PathFilters,
    order: crate::search_index::GrepScanOrder,
) -> Option<(GrepResult, GrepExecutionPhaseTimings, Vec<Value>)> {
    let project_root = crate::grep_executor::project_root(ctx);
    let deadline = Instant::now() + scan_budget(&project_root);
    let deadline = crate::bounded_io::current().map_or(deadline, |io| io.deadline.min(deadline));
    // Keep a caller's I/O policy, but native grep needs independent failure
    // state for each source. A stalled read must not stop unrelated repositories.
    let source_budget = || {
        crate::bounded_io::current()
            .unwrap_or_else(|| {
                crate::bounded_io::Budget::after(deadline.saturating_duration_since(Instant::now()))
            })
            .capped(deadline)
    };
    let io = crate::bounded_io::capture();
    let query = crate::search_index::decompose_grep_pattern(pattern);
    let mut merge = crate::grep_executor::merge::GrepMerge::new(&project_root, params.max_results);
    let plan = CandidatePlan::new(pattern);
    let mut gaps = Gaps::default();
    let mut phases = GrepExecutionPhaseTimings::default();
    let mut scope_has_files = false;
    let coverage = session.coverage();
    for root in &scope.roots {
        if Instant::now() >= deadline {
            merge.scan_deadline_reached();
            scope_has_files = true;
            break;
        }
        let search_root = &root.search_root;
        if root.uses_held_checkout()
            || search_root.is_file()
            || !search_root.starts_with(session.root())
        {
            let _io = crate::bounded_io::enter(Some(source_budget()));
            let single = GrepScope {
                roots: vec![root.clone()],
                multi_root: false,
                per_root_max: scope.per_root_max,
                explicit_single_file: scope.explicit_single_file,
            };
            let (result, root_phases) =
                crate::grep_executor::execute_profiled_with_filters_in_order(
                    ctx, pattern, &single, params, filters, order,
                );
            scope_has_files |= root_phases.indexed_scope_has_files.unwrap_or(true);
            merge.add(result);
            continue;
        }
        let max_results = if scope.roots.len() > 1 {
            scope.per_root_max
        } else {
            params.max_results
        };
        let scoped_filters;
        let filters = if normalize_path(search_root) != normalize_path(session.root()) {
            scoped_filters = filters.clone().with_secondary_filter_root(search_root);
            &scoped_filters
        } else {
            filters
        };
        let mut sources = Vec::new();
        for (child, text) in child_texts(ctx, session, search_root) {
            let text = match text {
                Ok(text) => text,
                Err(reason) => {
                    gaps.child(&child, reason);
                    continue;
                }
            };
            if matches!(text, ChildText::Loading) {
                let _io = crate::bounded_io::enter(Some(source_budget()));
                let search_root = if search_root.starts_with(&child.root) {
                    search_root
                } else {
                    &child.root
                };
                let mut counts = crate::grep_executor::ScopeFileCounts::default();
                let result = crate::grep_executor::fallback_grep_counted(
                    &project_root,
                    search_root,
                    &child.root,
                    pattern,
                    filters,
                    max_results,
                    IndexStatus::Building,
                    params.path_exclusion,
                    &mut counts,
                    false,
                    order,
                );
                if let Some(reason) = result.index_read_gaps.first() {
                    gaps.child(&child, reason.clone());
                } else if let Some(reason) = crate::grep_executor::walk_coverage_note(&result) {
                    gaps.child(&child, reason);
                } else if result.skipped_foreign_mounts > 0 {
                    gaps.child(&child, format!(
                        "(Fallback directory walk skipped {} foreign filesystem mount(s); results may be incomplete.)",
                        result.skipped_foreign_mounts
                    ));
                }
                scope_has_files |= counts.eligible > 0;
                phases
                    .walk_counts
                    .get_or_insert_with(Default::default)
                    .add(counts);
                merge.add(result);
                if Instant::now() >= deadline {
                    merge.scan_deadline_reached();
                    break;
                }
                continue;
            }
            if text.has_files(search_root) {
                sources.push((child, text));
            }
        }
        // Children are independent indexes, so they are searched in parallel:
        // the parent's latency then tracks its largest child, not the sum.
        // Their path-ordered scans run at once, so they share one row budget.
        let row_budget = crate::search_index::PATH_ORDER_BATCH_ROW_BUDGET / sources.len().max(1);
        use rayon::prelude::*;
        let own_workspace = crate::project_content::own_agent_workspace();
        let judged = crate::data_layer::read_fence::judged_call();
        // Rayon's threads know nothing about the call they work for.
        let as_this_call = || {
            (
                crate::data_layer::read_fence::own_workspace_guard(own_workspace.clone()),
                crate::data_layer::read_fence::carry_judged_call(judged.clone()),
                crate::bounded_io::enter(io.clone()),
            )
        };
        let job = crate::executor::current_job_cancellation();
        let search = |snapshot: &SearchIndexSnapshot,
                      admit: Option<&mut dyn FnMut(usize) -> bool>| {
            let (result, timings) = snapshot
                .search_grep_profiled_with_filters_and_query_in_order_with_row_budget(
                    pattern,
                    &query,
                    filters,
                    search_root,
                    max_results,
                    params.path_exclusion,
                    order,
                    row_budget,
                    deadline.saturating_duration_since(Instant::now()),
                    job.clone(),
                    admit,
                )
                .unwrap_or_else(|error| {
                    (
                        crate::grep_executor::failed_index_grep(error),
                        GrepQueryPhaseTimings::default(),
                    )
                });
            note_answer_found(&project_root, &result);
            (result, timings)
        };
        // As many children at once as there are threads to search them, so that
        // the rows of the others are not held until the last one is done.
        for group in sources.chunks(rayon::current_num_threads().max(1)) {
            if Instant::now() >= deadline {
                merge.scan_deadline_reached();
                scope_has_files = true;
                break;
            }
            // The first answer is next to merge. Reserve part of the waiting
            // pool for each other child, and share the room they leave unused.
            let waiting = group.len().saturating_sub(1).max(1);
            let bytes = waiting_answer_bytes(&project_root);
            let share = AnswerRoom {
                rows: max_results / waiting,
                bytes: bytes / waiting,
            };
            let free = std::sync::Mutex::new(AnswerRoom {
                rows: max_results % waiting,
                bytes: bytes % waiting,
            });
            let answers = group
                .par_iter()
                .enumerate()
                .map(|(place, (child, text))| {
                    let _call = as_this_call();
                    let _io = crate::bounded_io::enter(Some(source_budget()));
                    let mut room = share;
                    let has_files = text.has_files_matching(search_root, filters);
                    let snapshot = match text.candidates(&plan) {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            if place > 0 {
                                room.release_unused(&free);
                            }
                            // A child view that cannot be read fails the call
                            // with its cause, as a single checkout's does.
                            let error = session.note_child_failure(child, "parent_trigram", &error);
                            return ChildAnswer {
                                has_files,
                                result: crate::grep_executor::failed_index_grep(
                                    std::io::Error::other(
                                        crate::data_layer::status::view_load_failure_message(error),
                                    ),
                                ),
                                unfinished: None,
                                timings: GrepQueryPhaseTimings::default(),
                            };
                        }
                    };
                    let mut pool_full = false;
                    let mut admit = |bytes| {
                        pool_full = !room.admit(&free, bytes);
                        !pool_full
                    };
                    let (result, timings) = if place == 0 {
                        search(&snapshot, None)
                    } else {
                        let answer = search(&snapshot, Some(&mut admit));
                        room.release_unused(&free);
                        answer
                    };
                    ChildAnswer {
                        has_files,
                        result,
                        unfinished: pool_full.then_some(snapshot),
                        timings,
                    }
                })
                .collect::<Vec<_>>();
            note_first_searches_done(&project_root);
            for answer in answers {
                scope_has_files |= answer.has_files;
                add_query_timings(&mut phases, answer.timings);
                let mut result = answer.result;
                let mut released = false;
                if let Some(snapshot) = answer.unfinished {
                    let cancelled = job
                        .as_ref()
                        .is_some_and(|job| job.cancel_requested_before_commit());
                    let mut out_of_time = Instant::now() >= deadline;
                    if !cancelled && !out_of_time {
                        let again = || {
                            let _call = as_this_call();
                            let _io = crate::bounded_io::enter(Some(source_budget()));
                            search(&snapshot, None)
                        };
                        // On a thread of the pool, as the first time: this
                        // thread may carry limits of the call that those don't.
                        let ((whole, mut timings), ()) = rayon::join(again, || ());
                        // The first search counted the same files.
                        timings.candidate_count = 0;
                        add_query_timings(&mut phases, timings);
                        out_of_time = whole.scan_deadline_reached;
                        note_rows_gone(&project_root, &result.matches);
                        note_rows_gone(&project_root, &whole.matches);
                        use_replayed_answer(&mut result, whole);
                        released = true;
                    }
                    // Marked the way the search of a single repository is when
                    // it stops before its last file.
                    result.scan_deadline_reached |= out_of_time;
                    result.engine_capped |= out_of_time || cancelled;
                }
                if !released {
                    note_rows_gone(&project_root, &result.matches);
                }
                merge.add(result);
            }
        }
        gaps.scope(&coverage, search_root);
    }
    phases.indexed_scope_has_files = Some(scope_has_files || !gaps.is_empty());
    Some((merge.finish(), phases, gaps.into_values()))
}

/// The parent session's glob answer for `search_roots`.
#[doc(hidden)]
pub struct GlobFanOut {
    pub files: Vec<PathBuf>,
    pub indexed_mtimes: HashMap<PathBuf, SystemTime>,
    pub scope_has_files: bool,
    pub entries_visited: usize,
    pub index_wait: Duration,
    pub walk_time: Duration,
    pub indexed: bool,
    pub walked: bool,
    pub walk_truncated: bool,
    pub walk_time_limit_reached: bool,
    pub skipped_foreign_mounts: usize,
    pub gaps: Vec<Value>,
}

/// The parent session's glob: each root is answered from the warm trigram
/// snapshots of the children it overlaps, walking children whose indexes are
/// still building. The runtime supplies the session view.
#[doc(hidden)]
pub fn glob_fan_out(
    ctx: &impl IndexHost,
    session: &dyn ParentView,
    search_roots: &[PathBuf],
    pattern: &str,
) -> Option<GlobFanOut> {
    let (_, filters) = crate::grep_executor::glob_path_filters(pattern).ok()?;
    let mut answer = GlobFanOut {
        files: Vec::new(),
        indexed_mtimes: HashMap::new(),
        scope_has_files: false,
        entries_visited: 0,
        index_wait: Duration::ZERO,
        walk_time: Duration::ZERO,
        indexed: false,
        walked: false,
        walk_truncated: false,
        walk_time_limit_reached: false,
        skipped_foreign_mounts: 0,
        gaps: Vec::new(),
    };
    let mut gaps = Gaps::default();
    let coverage = session.coverage();
    for search_root in search_roots {
        let search_root =
            std::fs::canonicalize(search_root).unwrap_or_else(|_| search_root.clone());
        if !search_root.starts_with(session.root()) {
            gaps.push(
                "outside_child_repositories",
                search_root.display().to_string(),
                "outside the parent folder; a parent folder indexes only its repositories".into(),
            );
            continue;
        }
        let index_started = Instant::now();
        let children = child_texts(ctx, session, &search_root);
        answer.index_wait += index_started.elapsed();
        let scoped = normalize_path(&search_root) != normalize_path(session.root());
        for (child, text) in children {
            let text = match text {
                Ok(text) => text,
                Err(reason) => {
                    gaps.child(&child, reason);
                    continue;
                }
            };
            let secondary_root = scoped.then_some(child.root.as_path());
            if matches!(text, ChildText::Loading) {
                let child_root = if search_root.starts_with(&child.root) {
                    &search_root
                } else {
                    &child.root
                };
                let walk_started = Instant::now();
                let filters = secondary_root.map_or_else(
                    || filters.clone(),
                    |root| filters.clone().with_secondary_filter_root(root),
                );
                let outcome = crate::grep_executor::bounded_fallback_walk_files_for_target(
                    &search_root,
                    child_root,
                    &filters,
                    false,
                    "glob",
                );
                answer.walk_time += walk_started.elapsed();
                if let Some(reason) = outcome.error {
                    gaps.child(&child, reason);
                } else if outcome.walk_truncated {
                    gaps.child(&child, "(Fallback directory walk stopped early: file-count or time budget reached; results may be incomplete.)".into());
                } else if outcome.skipped_foreign_mounts > 0 {
                    gaps.child(&child, format!(
                        "(Fallback directory walk skipped {} foreign filesystem mount(s); results may be incomplete.)",
                        outcome.skipped_foreign_mounts
                    ));
                }
                answer.walked = true;
                answer.walk_truncated |= outcome.walk_truncated;
                answer.walk_time_limit_reached |= outcome.walk_time_limit_reached;
                answer.skipped_foreign_mounts += outcome.skipped_foreign_mounts;
                answer.scope_has_files |= !outcome.files.is_empty();
                answer.entries_visited += outcome.entries_visited;
                answer.files.extend(outcome.files);
                continue;
            }
            let snapshot = text.listing();
            let (files, scope_has_files, visited) =
                snapshot.glob_profiled(pattern, &search_root, secondary_root, false);
            answer.indexed = true;
            answer
                .indexed_mtimes
                .extend(files.iter().filter_map(|path| {
                    snapshot
                        .file_modified(path)
                        .map(|time| (path.clone(), time))
                }));
            answer.scope_has_files |= scope_has_files;
            answer.entries_visited += visited;
            answer.files.extend(files);
        }
        gaps.scope(&coverage, &search_root);
    }
    answer.files.sort();
    answer.files.dedup();
    answer.scope_has_files |= !gaps.is_empty();
    answer.gaps = gaps.into_values();
    Some(answer)
}
