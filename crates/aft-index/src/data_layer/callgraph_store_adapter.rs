use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde::Serialize;
use tree_sitter::Node;

use crate::callgraph::{self, TraceToSymbolCandidate};
use crate::callgraph_store::access::CallgraphStoreAccess;
use crate::callgraph_store::{
    call_is_named, CallGraphRead, CallGraphStoreError, StoreCallSite, StoreNode,
    StoreUnresolvedCall, MACRO_BODY_CALL_REF_KIND, MACRO_MENTION_REF_KIND,
    UNRESOLVED_CALL_SITE_COUNT_LIMIT,
};
use crate::data_layer::callgraph_query_host::CallgraphQueryHost;
use crate::data_layer::callgraph_roots::{RootKind, RootTally, Roots};
use crate::edit::line_col_to_byte;
use crate::error::AftError;
use crate::feature_status::{cause, IndexObservation};
use crate::file_kind::is_test_file;
use crate::list_envelope::{ListEnvelope, Unit};
use crate::parser::{
    detect_language_from_source, extract_symbols_from_tree, parse_resolved_source, FileParser,
    SharedSymbolCache,
};
use crate::protocol::Response;
use crate::symbols::Symbol;

pub type StoreAdapterResult<T> = Result<T, CallGraphStoreError>;

mod tracked_bindings;
use tracked_bindings::{
    callback_with_parameter, declaration_scope, is_function, local_definition, luau_declared_names,
    TrackedBindings,
};

pub use crate::list_surfaces::callgraph as callgraph_surface;
pub use callgraph_surface::*;

const TRACE_DATA_RESOLVER_PROVENANCE: &str = "treesitter+resolver";
// A hub trace includes only 15 representative paths in the response. A 10k
// expansion budget leaves ample room for ordinary traces while preventing a
// layered call graph from unfolding millions of path prefixes synchronously.
const TRACE_TO_EXPANSION_BUDGET: usize = 10_000;
// Count examined caller sites, including boundary checks, not symbols: one
// hub can have thousands of callers before the walk advances a level.
const IMPACT_EXPANSION_BUDGET: usize = 10_000;
const IMPACT_BUDGET_NOTE: &str = "traversal capped";
const TRACE_TO_RETAINED_PATH_LIMIT: usize = HUB_SUMMARY_LIMIT * 4;
/// Maximum number of macro-template and macro-invocation entries added to one
/// `callers` answer; further ones are not listed.
#[doc(hidden)]
pub const MACRO_VIA_ENTRY_LIMIT: usize = 50;
/// Maximum number of unanalyzed macro mentions counted exactly in one
/// `callers` answer; beyond it the note reports the count as a lower bound.
#[doc(hidden)]
pub const MACRO_MENTION_COUNT_LIMIT: usize = 100;
/// Maximum number of mention locations written out in the unanalyzed-macro
/// note; further locations are counted but not shown.
const MACRO_MENTION_SHOWN: usize = 5;

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[doc(hidden)]
pub const CALLBACK_REFERENCE_LABEL: &str = " (callback reference)";
pub(crate) const UNRESOLVED_CALLERS_NOTE: &str = "Incomplete: {count} call site{plural} in the analyzed {language} code could not be resolved, so a dynamic or indirect call may still reach `{symbol}`.";
const UNRESOLVED_NAMED_CALLERS_NOTE: &str = "Incomplete: {count} call site{plural} named `{symbol}` in the analyzed {language} code could not be resolved; additional callers may be missing.";
const TEST_FILTER_NOTE: &str = "Test filtering incomplete: AFT could not tell whether {count} caller site{plural} {verb} test code, so {subject} still shown.";

#[derive(Debug, Clone, Serialize)]
pub struct StoreHubSummary {
    pub message: String,
    pub total: usize,
    pub hidden_tests: usize,
    pub shown: usize,
    pub threshold: usize,
    pub limit: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub counts_are_lower_bounds: bool,
}

#[derive(Debug, Clone, Default)]
struct EdgeMarker {
    approximate: Option<bool>,
    resolved_by: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreCallersResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved_callers: Option<StoreUnresolvedCallers>,
    #[serde(skip_serializing_if = "is_zero")]
    pub callback_dependencies: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_reference_label: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_filter_note: Option<String>,
    pub symbol: String,
    pub file: String,
    pub callers: Vec<StoreCallerGroup>,
    pub total_callers: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub hidden_test_callers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_summary: Option<StoreHubSummary>,
    pub scanned_files: usize,
    pub depth_limited: bool,
    pub truncated: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callers_list_envelope: Option<ListEnvelope>,
    /// Present when the target's name appears inside Rust macro token trees
    /// that could not be parsed, so the caller list may be incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macro_note: Option<StoreMacroNote>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<StoreIncompleteNote>,
}

const UNRESOLVED_CALLER_SITES_LIMIT: usize = 5;

#[derive(Debug, Clone, Serialize)]
pub struct StoreUnresolvedCallers {
    pub name: String,
    pub total: usize,
    pub sites: Vec<StoreUnresolvedCallerSite>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sites_list_envelope: Option<ListEnvelope>,
}

impl StoreUnresolvedCallers {
    /// `sites` are the first of `total`; `None` when there are none.
    fn new(name: &str, total: usize, sites: Vec<StoreUnresolvedCallerSite>) -> Option<Self> {
        (total > 0).then(|| Self {
            name: name.to_string(),
            total,
            sites_list_envelope: (total > sites.len()).then(|| {
                ListEnvelope::new(
                    sites.len(),
                    crate::list_envelope::Total::Exact(total),
                    Unit::Sites,
                    vec![crate::list_envelope::Reason::Cap],
                    &["includeTests"],
                )
            }),
            sites,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreUnresolvedCallerSite {
    pub file: String,
    pub line: u32,
    pub calling_function: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreIncompleteNote {
    pub complete: bool,
    pub unresolved_call_sites: usize,
    pub incomplete_reason: String,
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn empty_receiver_note(
    store: &impl CallGraphRead,
    target: &StoreNode,
    count: usize,
    include_tests: bool,
) -> StoreAdapterResult<Option<StoreIncompleteNote>> {
    if count != 0 {
        return Ok(None);
    }
    receiver_note(store, target, count, include_tests)
}

/// Unresolved calls that could add callers to the `count` found: those of the
/// target's name, or with none found any in its language.
fn receiver_note(
    store: &impl CallGraphRead,
    target: &StoreNode,
    count: usize,
    include_tests: bool,
) -> StoreAdapterResult<Option<StoreIncompleteNote>> {
    if count > 0 {
        return named_callers_note(store, target, include_tests);
    }
    let unresolved = store.unresolved_call_site_count(target.lang, include_tests)?;
    Ok(incomplete_note(UNRESOLVED_CALLERS_NOTE, unresolved, target))
}

fn named_callers_note(
    store: &impl CallGraphRead,
    target: &StoreNode,
    include_tests: bool,
) -> StoreAdapterResult<Option<StoreIncompleteNote>> {
    let unresolved =
        store.unresolved_call_site_count_named(&target.name, target.lang, include_tests)?;
    Ok(incomplete_note(
        UNRESOLVED_NAMED_CALLERS_NOTE,
        unresolved,
        target,
    ))
}

fn incomplete_note(
    template: &str,
    unresolved_call_sites: usize,
    target: &StoreNode,
) -> Option<StoreIncompleteNote> {
    let count_text = if unresolved_call_sites == UNRESOLVED_CALL_SITE_COUNT_LIMIT {
        format!("at least {unresolved_call_sites}")
    } else {
        unresolved_call_sites.to_string()
    };
    (unresolved_call_sites > 0).then(|| StoreIncompleteNote {
        complete: false,
        unresolved_call_sites,
        incomplete_reason: template
            .replace("{count}", &count_text)
            .replace(
                "{plural}",
                if unresolved_call_sites == 1 { "" } else { "s" },
            )
            .replace("{language}", &format!("{:?}", target.lang))
            .replace("{symbol}", &target.name),
    })
}

/// The unresolved calls that name `target`: possible callers of it.
fn unresolved_callers_named(
    store: &impl CallGraphRead,
    target: &StoreNode,
    include_tests: bool,
) -> StoreAdapterResult<Option<StoreUnresolvedCallers>> {
    let (total, sites) = store.unresolved_call_sites_named(
        &target.name,
        target.lang,
        include_tests,
        UNRESOLVED_CALLER_SITES_LIMIT,
    )?;
    let sites = sites
        .into_iter()
        .map(|site| StoreUnresolvedCallerSite {
            file: site.file,
            line: site.line,
            calling_function: site.caller_symbol,
        })
        .collect();
    Ok(StoreUnresolvedCallers::new(&target.name, total, sites))
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreMacroNote {
    pub message: String,
    /// Unanalyzed mention locations found (extraction keeps one per name and
    /// file), capped at `MACRO_MENTION_COUNT_LIMIT`.
    pub mentions: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub mentions_is_lower_bound: bool,
    /// `file:line` of the first mentions.
    pub sites: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreCallerGroup {
    pub file: String,
    pub callers: Vec<StoreCallerEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreCallerEntry {
    #[serde(skip_serializing_if = "is_false")]
    pub test_status_unknown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<&'static str>,
    pub symbol: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    /// The macro (`name!`) whose template makes the call. Set on the sites
    /// that invoke that macro: the call runs there once the macro expands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreCallTreeNode {
    pub name: String,
    pub file: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub resolved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    pub children: Vec<StoreCallTreeNode>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub work_gap: Option<crate::callgraph::CallTreeWorkGap>,
    pub depth_limited: bool,
    pub truncated: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub hidden_test_callers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree_list_envelope: Option<ListEnvelope>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreImpactResult {
    #[serde(skip_serializing_if = "is_false")]
    pub counts_are_lower_bounds: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub callback_dependencies: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_reference_label: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_filter_note: Option<String>,
    pub symbol: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub parameters: Vec<String>,
    pub total_affected: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub hidden_test_callers: usize,
    pub affected_files: usize,
    pub callers: Vec<StoreImpactCaller>,
    /// Distinct roots among the affected callers (test callers only when
    /// tests are included), per kind.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub root_counts: BTreeMap<RootKind, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_summary: Option<StoreHubSummary>,
    pub depth_limited: bool,
    pub truncated: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sites_list_envelope: Option<ListEnvelope>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<StoreIncompleteNote>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreImpactCaller {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relation: Option<&'static str>,
    pub caller_symbol: String,
    pub caller_file: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// The caller's kind when it is a root: nothing in the repository
    /// calls it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<RootKind>,
    /// The entry attribute of a root of kind `attribute`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_expression: Option<String>,
    pub parameters: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreTraceHop {
    pub symbol: String,
    pub file: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Whether the function is exported. An exported function a caller
    /// reaches stays inside the path; only a root ends it.
    #[serde(skip_serializing_if = "is_false")]
    pub exported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
}

/// One path of callers, from its root (the first hop, which nothing in the
/// repository calls) to the traced symbol (the last hop).
#[derive(Debug, Clone, Serialize)]
pub struct StoreTracePath {
    /// The first hop's kind as a root.
    pub root: RootKind,
    /// The first hop's entry attribute, for a root of kind `attribute`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    pub hops: Vec<StoreTraceHop>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreTraceToResult {
    pub target_symbol: String,
    pub target_file: String,
    pub paths: Vec<StoreTracePath>,
    pub total_paths: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub total_paths_is_lower_bound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_summary: Option<StoreHubSummary>,
    /// Distinct roots of every path found (test paths only when tests are
    /// included), per kind.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub root_counts: BTreeMap<RootKind, usize>,
    pub max_depth_reached: bool,
    /// Paths the trace stopped before a root: at the depth limit, or where
    /// every caller was already on the path.
    pub truncated_paths: usize,
    /// `Some(false)` when unresolved calls name a function a shown path ends
    /// at with no caller found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complete: Option<bool>,
    /// Those calls, when the traced symbol itself is such a root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved_callers: Option<StoreUnresolvedCallers>,
    /// One line for each other such root's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreTraceToSymbolHop {
    pub symbol: String,
    pub file: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreTraceToSymbolResult {
    pub path: Option<Vec<StoreTraceToSymbolHop>>,
    pub complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// With reason `unresolved_call`: unresolved calls of the target's name in
    /// the functions the search reached. A call through a renamed value isn't
    /// among them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unresolved_callers: Option<StoreUnresolvedCallers>,
}

#[derive(Clone)]
enum ForwardCall {
    Resolved(StoreCallSite),
    Unresolved(StoreUnresolvedCall),
}

#[derive(Clone)]
enum TraceForwardCall {
    Resolved(StoreCallSite),
    Unresolved(StoreUnresolvedCall),
    Omitted { start: usize, end: usize },
}

impl TraceForwardCall {
    fn byte_start(&self) -> usize {
        match self {
            Self::Resolved(site) => site.byte_start,
            Self::Unresolved(call) => call.byte_start,
            Self::Omitted { start, .. } => *start,
        }
    }

    fn byte_end(&self) -> usize {
        match self {
            Self::Resolved(site) => site.byte_end,
            Self::Unresolved(call) => call.byte_end,
            Self::Omitted { end, .. } => *end,
        }
    }

    fn line(&self) -> u32 {
        match self {
            Self::Resolved(site) => site.line,
            Self::Unresolved(call) => call.line,
            // An admitted target of the same call site still takes precedence.
            Self::Omitted { .. } => u32::MAX,
        }
    }

    fn matches_position(&self, byte_start: usize, byte_end: usize) -> bool {
        self.byte_start() == byte_start && self.byte_end() == byte_end
    }
}

impl ForwardCall {
    fn byte_start(&self) -> usize {
        match self {
            Self::Resolved(site) => site.byte_start,
            Self::Unresolved(call) => call.byte_start,
        }
    }

    fn line(&self) -> u32 {
        match self {
            Self::Resolved(site) => site.line,
            Self::Unresolved(call) => call.line,
        }
    }

    fn call_site_key(&self) -> (String, u32, String) {
        match self {
            Self::Resolved(site) => (
                site.caller.file.clone(),
                site.line,
                format!("{}::{}", site.target_file, site.target_symbol),
            ),
            Self::Unresolved(call) => (call.caller.file.clone(), call.line, call.symbol.clone()),
        }
    }
}

#[derive(Clone)]
struct ResolvedStoreSymbol {
    representative: StoreNode,
    nodes: Vec<StoreNode>,
}

#[derive(Clone)]
struct TraceElem {
    node: StoreNode,
    edge: EdgeMarker,
    /// The test fact of the call site that reached this node, if any.
    caller_is_test: Option<bool>,
}

fn edge_marker(site: &StoreCallSite) -> EdgeMarker {
    if let Some(resolved_by) = site.supplemental_resolution() {
        EdgeMarker {
            approximate: Some(site.approximate()),
            resolved_by: Some(resolved_by.to_string()),
        }
    } else {
        EdgeMarker::default()
    }
}

fn edge_approximate(site: &StoreCallSite) -> Option<bool> {
    site.supplemental_resolution().map(|_| site.approximate())
}

fn edge_resolved_by(site: &StoreCallSite) -> Option<String> {
    site.supplemental_resolution().map(ToString::to_string)
}

fn test_hidden_summary(
    kind: &str,
    total: usize,
    hidden_tests: usize,
    shown: usize,
) -> StoreHubSummary {
    StoreHubSummary {
        message: format!(
            "Next: {total} {kind} ({hidden_tests} in tests, hidden — pass includeTests) — narrow with scope"
        ),
        total,
        hidden_tests,
        shown,
        threshold: HUB_SUMMARY_THRESHOLD,
        limit: HUB_SUMMARY_LIMIT,
        counts_are_lower_bounds: false,
    }
}

fn included_summary(
    kind: &str,
    total: usize,
    hidden_tests: usize,
    shown: usize,
) -> StoreHubSummary {
    let test_note = if hidden_tests == 0 {
        String::new()
    } else {
        format!(" ({hidden_tests} in tests, included)")
    };
    StoreHubSummary {
        message: format!("Next: {total} {kind}{test_note} — showing {shown}; narrow with scope"),
        total,
        hidden_tests,
        shown,
        threshold: HUB_SUMMARY_THRESHOLD,
        limit: HUB_SUMMARY_LIMIT,
        counts_are_lower_bounds: false,
    }
}

fn lower_bound_trace_summary(
    total: usize,
    hidden_tests: usize,
    shown: usize,
    include_tests: bool,
) -> StoreHubSummary {
    let test_note = if include_tests {
        if hidden_tests == 0 {
            " (test-path count also incomplete)".to_string()
        } else {
            format!(" (at least {hidden_tests} in tests, included)")
        }
    } else if hidden_tests == 0 {
        " (additional test paths may be uncounted — pass includeTests)".to_string()
    } else {
        format!(" (at least {hidden_tests} in tests, hidden — pass includeTests)")
    };
    StoreHubSummary {
        message: format!(
            "Next: at least {total} paths{test_note} — showing {shown}; traversal capped; narrow with scope"
        ),
        total,
        hidden_tests,
        shown,
        threshold: HUB_SUMMARY_THRESHOLD,
        limit: HUB_SUMMARY_LIMIT,
        counts_are_lower_bounds: true,
    }
}

fn callsite_is_from_test(site: &StoreCallSite) -> bool {
    is_test_file(&site.caller.file) || site.caller_is_test == Some(true)
}

fn unknown_test_note(sites: &[StoreCallSite], include_tests: bool) -> Option<String> {
    test_filter_note_for_count(unknown_test_caller_count(sites), include_tests)
}

fn unknown_test_caller_count(sites: &[StoreCallSite]) -> usize {
    sites
        .iter()
        .filter(|site| {
            site.caller.lang == crate::parser::LangId::Rust
                && !is_test_file(&site.caller.file)
                && site.caller_is_test.is_none()
        })
        .count()
}

#[doc(hidden)]
pub fn test_filter_note_for_count(count: usize, include_tests: bool) -> Option<String> {
    (!include_tests && count > 0).then(|| {
        TEST_FILTER_NOTE
            .replace("{count}", &count.to_string())
            .replace("{plural}", if count == 1 { "" } else { "s" })
            .replace("{verb}", if count == 1 { "is" } else { "are" })
            .replace("{subject}", if count == 1 { "it is" } else { "they are" })
    })
}

fn dedup_sites_for_summary(sites: Vec<StoreCallSite>) -> Vec<StoreCallSite> {
    let mut seen = BTreeSet::new();
    sites
        .into_iter()
        .filter(|site| seen.insert((site.caller.symbol.clone(), site.target_symbol.clone())))
        .collect()
}

fn trace_path_shape(path: &StoreTracePath) -> Vec<(String, String)> {
    path.hops
        .iter()
        .map(|hop| (hop.file.clone(), hop.symbol.clone()))
        .collect()
}

fn dedup_paths_for_summary(paths: Vec<StoreTracePath>) -> Vec<StoreTracePath> {
    let mut seen = BTreeSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(trace_path_shape(path)))
        .collect()
}

/// Paths by root kind (programs' starts first), then root symbol and file,
/// then length, then the hops themselves, so the order never depends on how
/// the walk met them.
fn trace_path_order(left: &StoreTracePath, right: &StoreTracePath) -> std::cmp::Ordering {
    fn root(path: &StoreTracePath) -> (&str, &str) {
        path.hops
            .first()
            .map(|hop| (hop.symbol.as_str(), hop.file.as_str()))
            .unwrap_or(("", ""))
    }
    fn hops(path: &StoreTracePath) -> impl Iterator<Item = (&str, &str, u32)> {
        path.hops
            .iter()
            .map(|hop| (hop.file.as_str(), hop.symbol.as_str(), hop.line))
    }
    left.root
        .cmp(&right.root)
        .then_with(|| root(left).cmp(&root(right)))
        .then(left.hops.len().cmp(&right.hops.len()))
        .then_with(|| hops(left).cmp(hops(right)))
}

/// The path `elems` walked, from its root (the last element) to the traced
/// symbol, with the root's kind.
fn store_trace_path(elems: &[TraceElem], root: RootKind) -> StoreTracePath {
    let hops = elems
        .iter()
        .rev()
        .map(|elem| StoreTraceHop {
            symbol: elem.node.symbol.clone(),
            file: elem.node.file.clone(),
            line: elem.node.line,
            signature: elem.node.signature.clone(),
            exported: elem.node.exported || elem.node.entry.default_export,
            approximate: elem.edge.approximate,
            resolved_by: elem.edge.resolved_by.clone(),
        })
        .collect();
    let attribute = (root == RootKind::Attribute)
        .then(|| {
            elems
                .last()
                .and_then(|elem| elem.node.entry.entry_attribute.clone())
        })
        .flatten();
    StoreTracePath {
        root,
        attribute,
        hops,
    }
}

/// Whether `site` is `node` calling itself. A function's calls to itself
/// do not make it reachable from anywhere else, so they do not keep it
/// from being a root.
fn calls_itself(site: &StoreCallSite, node: &StoreNode) -> bool {
    site.caller.file == node.file && site.caller.symbol == node.symbol
}

fn retain_trace_path(retained: &mut Vec<StoreTracePath>, path: StoreTracePath) {
    retained.push(path);
    if retained.len() <= TRACE_TO_RETAINED_PATH_LIMIT {
        return;
    }
    retained.sort_by(trace_path_order);
    *retained = dedup_paths_for_summary(std::mem::take(retained))
        .into_iter()
        .take(TRACE_TO_RETAINED_PATH_LIMIT)
        .collect();
}

fn count_test_call_tree_nodes(node: &StoreCallTreeNode) -> usize {
    node.children
        .iter()
        .map(|child| usize::from(is_test_file(&child.file)) + count_test_call_tree_nodes(child))
        .sum()
}

fn filter_call_tree_tests(node: &mut StoreCallTreeNode) {
    node.children.retain(|child| !is_test_file(&child.file));
    for child in &mut node.children {
        filter_call_tree_tests(child);
    }
}

pub fn callers_result(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreCallersResult> {
    let target = resolve_symbol_query(store, file, symbol)?;
    let mut result = known_callers_of(store, &target, depth, include_tests)?;
    let target = &target.representative;
    let count = result.total_callers - result.hidden_test_callers;
    if count == 0 {
        result.unresolved_callers = unresolved_callers_named(store, target, include_tests)?;
    }
    result.incomplete = receiver_note(store, target, count, include_tests)?;
    Ok(result)
}

/// The callers of `symbol` that [`callers_result`] lists, macro calls
/// included, without its notes on calls that could not be resolved. For a
/// symbol with no caller those notes read files across its whole language, so
/// use this where they are not shown.
pub fn known_callers(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreCallersResult> {
    let target = resolve_symbol_query(store, file, symbol)?;
    known_callers_of(store, &target, depth, include_tests)
}

fn known_callers_of(
    store: &impl CallGraphRead,
    target: &ResolvedStoreSymbol,
    depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreCallersResult> {
    let effective_depth = depth.max(1);
    let mut visited = HashMap::new();
    let mut sites = Vec::new();
    let mut boundary = BTreeSet::new();
    let callers_by_symbol = prefetch_callers(
        store,
        &target.representative.file,
        &target.representative.symbol,
        effective_depth,
    )?;

    collect_callers_recursive(
        &callers_by_symbol,
        &target.representative.file,
        &target.representative.symbol,
        effective_depth,
        0,
        &mut visited,
        &mut sites,
        &mut boundary,
    )?;
    let (depth_limited, truncated, _) = omitted_boundary_callers(store, boundary, &visited)?;

    let mut sites = dedup_call_sites(sites);
    sites.sort_by(|left, right| {
        left.caller
            .file
            .cmp(&right.caller.file)
            .then(left.line.cmp(&right.line))
            .then(left.caller.symbol.cmp(&right.caller.symbol))
    });
    let pre_filter_count = sites.len();
    let unknown_test_callers = unknown_test_caller_count(&sites);
    let hidden_tests = sites
        .iter()
        .filter(|site| callsite_is_from_test(site))
        .count();
    let visible_sites = sites
        .into_iter()
        .filter(|site| include_tests || !callsite_is_from_test(site))
        .collect::<Vec<_>>();
    let post_filter_count = visible_sites.len();
    let callback_dependencies = visible_sites
        .iter()
        .filter(|site| site.kind == "callback_ref")
        .count();

    let summarize = hub_selector_activated(post_filter_count);
    let visible_sites = if summarize {
        dedup_sites_for_summary(visible_sites)
            .into_iter()
            .take(HUB_SUMMARY_LIMIT)
            .collect::<Vec<_>>()
    } else {
        visible_sites
    };
    let shown = visible_sites.len();

    // Keep the pre-filter count (including test callers) in the legacy JSON
    // field. The envelope holds the count after test filtering; the text
    // heading uses the envelope when present.
    let total_callers = pre_filter_count;

    // Omit hub_summary when test filtering changes the caller count to avoid contradictory summary figures in the JSON output.
    let hub_summary = if summarize {
        if !include_tests && pre_filter_count != post_filter_count {
            None
        } else {
            Some(if include_tests {
                included_summary("callers", pre_filter_count, hidden_tests, shown)
            } else {
                test_hidden_summary("callers", pre_filter_count, hidden_tests, shown)
            })
        }
    } else {
        None
    };

    let mut groups: BTreeMap<String, Vec<StoreCallerEntry>> = BTreeMap::new();
    let mut listed = HashSet::new();
    for site in visible_sites {
        listed.insert((site.caller.file.clone(), site.line));
        groups
            .entry(site.caller.file.clone())
            .or_default()
            .push(StoreCallerEntry {
                test_status_unknown: site.caller.lang == crate::parser::LangId::Rust
                    && site.caller_is_test.is_none()
                    && !is_test_file(&site.caller.file),
                relation: (site.kind == "callback_ref").then_some("callback_reference"),
                symbol: site.caller.symbol.clone(),
                line: site.line,
                approximate: edge_approximate(&site),
                resolved_by: edge_resolved_by(&site),
                via: None,
            });
    }

    let is_rust = target.representative.lang == crate::parser::LangId::Rust;
    // Template calls and unanalyzed mentions of the name are read in one
    // pass over the files that use it. Each asks for one more row than it
    // keeps, which tells an exact answer from a cut one.
    let (template_calls, mention_rows) = if is_rust {
        let mut rows = store.ref_sites_named(
            &target.representative.name,
            &[
                (MACRO_BODY_CALL_REF_KIND, MACRO_VIA_ENTRY_LIMIT + 1),
                (MACRO_MENTION_REF_KIND, MACRO_MENTION_COUNT_LIMIT + 1),
            ],
        )?;
        let mentions = rows.pop().unwrap_or_default();
        (rows.pop().unwrap_or_default(), mentions)
    } else {
        (Vec::new(), Vec::new())
    };
    let MacroVia {
        entries: via_entries,
        capped: via_capped,
    } = macro_via_entries(store, target, include_tests, &listed, template_calls)?;
    let via_count = via_entries.len();
    let unknown_macro_callers = via_entries
        .iter()
        .filter(|(_, entry)| entry.test_status_unknown)
        .count();
    let test_filter_note =
        test_filter_note_for_count(unknown_test_callers + unknown_macro_callers, include_tests);
    for (file, entry) in via_entries {
        groups.entry(file).or_default().push(entry);
    }
    let macro_note =
        unanalyzed_macro_note(&target.representative.name, include_tests, mention_rows);

    let depth_cut = truncated.max(usize::from(depth_limited));
    let callers_list_envelope = if via_capped {
        Some(build_callers_macro_cut_envelope(
            shown + via_count,
            post_filter_count + via_count,
            depth_cut,
        ))
    } else {
        build_callgraph_envelope(
            Unit::Items,
            shown + via_count,
            post_filter_count + via_count,
            depth_cut,
        )
    };

    Ok(StoreCallersResult {
        unresolved_callers: None,
        callback_dependencies,
        callback_reference_label: (callback_dependencies > 0).then_some(CALLBACK_REFERENCE_LABEL),
        test_filter_note,
        incomplete: None,
        symbol: target.representative.symbol.clone(),
        file: target.representative.file.clone(),
        callers: groups
            .into_iter()
            .map(|(file, callers)| StoreCallerGroup { file, callers })
            .collect(),
        total_callers: total_callers + via_count,
        hidden_test_callers: if include_tests { 0 } else { hidden_tests },
        hub_summary,
        scanned_files: store.indexed_file_count()?,
        depth_limited,
        truncated,
        callers_list_envelope,
        macro_note,
    })
}

/// Callers reached through `macro_rules!` templates that call the target
/// outside any item the template defines. Each such template contributes its
/// own call site (listed under the macro name, `name!`) and every invocation
/// of the macro (listed under the invoking symbol, annotated `via name!`).
///
/// Templates, invocations and the target are all matched by name only, so
/// every entry is marked name-resolved. When several symbols share the
/// target's name no entries are produced, because nothing tells which of them
/// a template calls. Only macros defined in the project have template refs.
/// At most `MACRO_VIA_ENTRY_LIMIT` entries are listed; `capped` says more
/// rows may exist past that, so the count is a lower bound.
struct MacroVia {
    entries: Vec<(String, StoreCallerEntry)>,
    capped: bool,
}

/// `template_calls` are the target name's template call rows, fetched with
/// one more than `MACRO_VIA_ENTRY_LIMIT` so a cut shows.
fn macro_via_entries(
    store: &impl CallGraphRead,
    target: &ResolvedStoreSymbol,
    include_tests: bool,
    listed: &HashSet<(String, u32)>,
    template_calls: Vec<crate::callgraph_store::StoreRefSite>,
) -> StoreAdapterResult<MacroVia> {
    let none = MacroVia {
        entries: Vec::new(),
        capped: false,
    };
    let name = &target.representative.name;
    if template_calls.is_empty() {
        return Ok(none);
    }
    let namesakes = store
        .nodes_matching(name)?
        .into_iter()
        .filter(|node| node.name == *name && !target.nodes.contains(node))
        .count();
    if namesakes > 0 {
        return Ok(none);
    }

    let name_match = |symbol: String, line: u32, via: Option<String>, test_status_unknown: bool| {
        StoreCallerEntry {
            test_status_unknown,
            relation: None,
            symbol,
            line,
            approximate: Some(true),
            resolved_by: Some("name_match".to_string()),
            via,
        }
    };
    let mut entries = Vec::new();
    let mut macros = BTreeSet::new();
    let mut capped = template_calls.len() > MACRO_VIA_ENTRY_LIMIT;
    for site in template_calls.into_iter().take(MACRO_VIA_ENTRY_LIMIT) {
        let Some(macro_name) = site.local_name else {
            continue;
        };
        if include_tests || !(is_test_file(&site.file) || site.is_test == Some(true)) {
            let unknown = site.is_test.is_none() && !is_test_file(&site.file);
            entries.push((
                site.file,
                name_match(macro_name.clone(), site.line, None, unknown),
            ));
        }
        macros.insert(macro_name);
    }
    for macro_name in macros {
        if capped {
            break;
        }
        let remaining = MACRO_VIA_ENTRY_LIMIT.saturating_sub(entries.len());
        // One row more than fits tells whether invocations are left out.
        let sites = store
            .ref_sites_named(&macro_name, &[("call", remaining + 1)])?
            .pop()
            .unwrap_or_default();
        capped = sites.len() > remaining;
        for site in sites.into_iter().take(remaining) {
            if (!include_tests && (is_test_file(&site.file) || site.is_test == Some(true)))
                || listed.contains(&(site.file.clone(), site.line))
            {
                continue;
            }
            let symbol = site
                .caller_symbol
                .unwrap_or_else(|| "<top-level>".to_string());
            let unknown = site.is_test.is_none() && !is_test_file(&site.file);
            entries.push((
                site.file,
                name_match(symbol, site.line, Some(macro_name.clone()), unknown),
            ));
        }
    }
    Ok(MacroVia { entries, capped })
}

/// A note naming where the target's name occurs inside Rust macro token trees
/// that could not be parsed as Rust. Calls there are invisible to the call
/// graph, so without the note an empty or short caller list would read as
/// complete when it may not be. `rows` are the name's mention rows, fetched
/// with one more than `MACRO_MENTION_COUNT_LIMIT`.
fn unanalyzed_macro_note(
    name: &str,
    include_tests: bool,
    rows: Vec<crate::callgraph_store::StoreRefSite>,
) -> Option<StoreMacroNote> {
    // The fetch stopped at one more than the limit, so more rows than the
    // limit means more mentions may exist past it. Judge that on the rows
    // as fetched: test files and repeated lines dropped below must not make
    // a cut count read as exact.
    let mentions_is_lower_bound = rows.len() > MACRO_MENTION_COUNT_LIMIT;
    let mut seen = BTreeSet::new();
    let mut sites = Vec::new();
    for row in rows {
        if !include_tests && is_test_file(&row.file) {
            continue;
        }
        if seen.insert((row.file.clone(), row.line)) {
            sites.push(format!("{}:{}", row.file, row.line));
        }
    }
    if sites.is_empty() {
        return None;
    }
    sites.truncate(MACRO_MENTION_COUNT_LIMIT);
    let mentions = sites.len();
    sites.truncate(MACRO_MENTION_SHOWN);
    let count = if mentions_is_lower_bound {
        format!("{mentions}+")
    } else {
        mentions.to_string()
    };
    let noun = if mentions == 1 { "mention" } else { "mentions" };
    let listed = if mentions > sites.len() {
        format!("{}, … (shown {} of {count})", sites.join(", "), sites.len())
    } else {
        sites.join(", ")
    };
    Some(StoreMacroNote {
        message: format!(
            "{count} {noun} of `{name}` inside macros could not be analyzed (one location per file): {listed}"
        ),
        mentions,
        mentions_is_lower_bound,
        sites,
    })
}

#[doc(hidden)]
pub fn macro_gap_paths(
    store: &impl CallGraphRead,
    file: &str,
) -> StoreAdapterResult<Vec<std::path::PathBuf>> {
    if Path::new(file).extension().and_then(|ext| ext.to_str()) != Some("rs") {
        return Ok(Vec::new());
    }
    let fence = super::read_fence::capture();
    let sites = store
        .ref_sites_named(
            crate::calls::MACRO_MENTION_OVERFLOW_KEY,
            &[(MACRO_MENTION_REF_KIND, super::surfaces::INDEX_GAP_PREVIEW)],
        )?
        .into_iter()
        .next()
        .unwrap_or_default();
    Ok(sites
        .into_iter()
        .map(|site| store.project_root().join(site.file))
        .filter(|path| fence.admits_walk_entry(path))
        .collect())
}

#[doc(hidden)]
pub fn disclose_macro_gaps(response: &mut Response, paths: Vec<std::path::PathBuf>) {
    if !response.success || paths.is_empty() {
        return;
    }
    response.data["complete"] = false.into();
    let gaps = response
        .data
        .as_object_mut()
        .expect("callers response")
        .entry("gaps")
        .or_insert_with(|| serde_json::json!([]));
    if let Some(gaps) = gaps.as_array_mut() {
        gaps.extend(paths.into_iter().map(|path| {
            serde_json::json!({
                "kind": "macro_mention_overflow",
                "path": path,
                "message": "1 file could not be analyzed",
            })
        }));
    }
}

pub fn call_tree_result(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreCallTreeNode> {
    let target = resolve_symbol_query(store, file, symbol)?;
    let mut visited = HashSet::new();
    let mut memo = CallTreeMemo::default();
    let mut remaining = crate::callgraph::CALL_TREE_NODE_BUDGET;
    let mut tree = call_tree_inner(
        store,
        &target,
        depth.min(100),
        0,
        &mut visited,
        &mut memo,
        true,
        &mut remaining,
    )?;
    if remaining == 0 && tree.truncated > 0 {
        tree.work_gap = Some(crate::callgraph::CallTreeWorkGap {
            complete: false,
            nodes_examined: crate::callgraph::CALL_TREE_NODE_BUDGET,
            gap: crate::callgraph::CALL_TREE_WORK_GAP.into(),
        });
    }
    let hidden_test_callers = if include_tests {
        0
    } else {
        count_test_call_tree_nodes(&tree)
    };
    if !include_tests {
        filter_call_tree_tests(&mut tree);
    }
    let (shown, total_children) = cap_items(&mut tree.children);
    tree.hidden_test_callers = hidden_test_callers;
    tree.tree_list_envelope = build_callgraph_envelope(
        Unit::Items,
        shown,
        total_children,
        tree.truncated.max(usize::from(tree.depth_limited)),
    );
    if tree.work_gap.is_some() {
        tree.tree_list_envelope = Some(ListEnvelope::new(
            shown,
            crate::list_envelope::Total::AtLeast(total_children),
            Unit::Items,
            vec![crate::list_envelope::Reason::Cap],
            &["symbol", "depth"],
        ));
    }
    Ok(tree)
}

pub fn impact_result(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreImpactResult> {
    impact_result_with_budget(
        store,
        file,
        symbol,
        depth,
        include_tests,
        IMPACT_EXPANSION_BUDGET,
    )
    .map(|(result, _)| result)
}

fn impact_result_with_budget(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    depth: usize,
    include_tests: bool,
    budget: usize,
) -> StoreAdapterResult<(StoreImpactResult, usize)> {
    let target = resolve_symbol_query(store, file, symbol)?;
    let effective_depth = depth.max(1);
    let mut visited = HashMap::new();
    let mut sites = Vec::new();
    let mut boundary = BTreeSet::new();
    let (callers_by_symbol, mut budget_exhausted, mut expansions, incomplete_keys) =
        if budget == usize::MAX {
            (
                prefetch_callers(
                    store,
                    &target.representative.file,
                    &target.representative.symbol,
                    effective_depth,
                )?,
                false,
                0,
                BTreeSet::new(),
            )
        } else {
            prefetch_impact_callers(
                store,
                &target.representative.file,
                &target.representative.symbol,
                effective_depth,
                budget,
            )?
        };

    collect_callers_recursive(
        &callers_by_symbol,
        &target.representative.file,
        &target.representative.symbol,
        effective_depth,
        0,
        &mut visited,
        &mut sites,
        &mut boundary,
    )?;
    let (depth_limited, truncated, boundary_counts) = if budget_exhausted {
        (false, 0, HashMap::new())
    } else if budget == usize::MAX {
        omitted_boundary_callers(store, boundary, &visited)?
    } else {
        boundary.retain(|key| !visited.contains_key(key));
        let boundary = boundary.into_iter().collect::<Vec<_>>();
        let (fetched, exhausted, examined) =
            store.direct_callers_bounded(&boundary, budget.saturating_sub(expansions))?;
        expansions += examined;
        budget_exhausted = exhausted;
        let mut counts = fetched
            .into_iter()
            .map(|(key, sites)| (key, dedup_call_site_count(sites)))
            .collect::<HashMap<_, _>>();
        let omitted = counts.values().copied().fold(0usize, usize::saturating_add);
        // An unscanned boundary symbol may look like a root only because its
        // callers were beyond the budget. Keep its root status unknown.
        if exhausted {
            counts.clear();
        }
        (omitted > 0, omitted, counts)
    };

    let mut sites = dedup_call_sites(sites);
    sites.sort_by(|left, right| {
        left.caller
            .file
            .cmp(&right.caller.file)
            .then(left.line.cmp(&right.line))
            .then(left.caller.symbol.cmp(&right.caller.symbol))
    });
    let pre_filter_count = sites.len();
    let test_filter_note = unknown_test_note(&sites, include_tests);
    let hidden_tests = sites
        .iter()
        .filter(|site| callsite_is_from_test(site))
        .count();
    let visible_sites = sites
        .into_iter()
        .filter(|site| include_tests || !callsite_is_from_test(site))
        .collect::<Vec<_>>();
    let post_filter_count = visible_sites.len();
    let callback_dependencies = visible_sites
        .iter()
        .filter(|site| site.kind == "callback_ref")
        .count();

    // Which affected callers are roots: nothing calls them, by the edges
    // this answer lists (calls and callback references). A caller whose own
    // callers were fetched is a root when the only ones are itself; one at
    // the depth limit has only a count of its callers, which cannot tell
    // calls to itself apart, so it is a root when that count is zero.
    let mut roots = Roots::for_read(store);
    let mut root_kinds: HashMap<(String, String), Option<RootKind>> = HashMap::new();
    let mut root_tally = RootTally::default();
    for site in &visible_sites {
        let key = (site.caller.file.clone(), site.caller.symbol.clone());
        if root_kinds.contains_key(&key) {
            continue;
        }
        let is_root = !incomplete_keys.contains(&key)
            && match callers_by_symbol.get(&key) {
                Some(callers) => callers
                    .iter()
                    .all(|caller| calls_itself(caller, &site.caller)),
                None => boundary_counts.get(&key) == Some(&0),
            };
        let kind = is_root.then(|| roots.kind(&site.caller, site.caller_is_test));
        if let Some(kind) = kind {
            root_tally.add(kind, &site.caller);
        }
        root_kinds.insert(key, kind);
    }

    let summarize = hub_selector_activated(post_filter_count);
    let affected_files = visible_sites
        .iter()
        .map(|site| site.caller.file.clone())
        .collect::<BTreeSet<_>>()
        .len();
    let visible_sites = if summarize {
        dedup_sites_for_summary(visible_sites)
            .into_iter()
            .take(HUB_SUMMARY_LIMIT)
            .collect::<Vec<_>>()
    } else {
        visible_sites
    };
    let shown = visible_sites.len();

    // `total_affected` is a legacy JSON field consumers read as the pre-filter
    // count; the requested-domain count lives in the envelope (see callers).
    let total_affected = pre_filter_count;

    // Omit hub_summary when test filtering changes the caller count to avoid contradictory summary figures in the JSON output.
    let hub_summary = if summarize {
        if !include_tests && pre_filter_count != post_filter_count {
            None
        } else {
            Some(if include_tests {
                included_summary("affected callers", pre_filter_count, hidden_tests, shown)
            } else {
                test_hidden_summary("affected callers", pre_filter_count, hidden_tests, shown)
            })
        }
    } else {
        None
    };

    let sites_list_envelope = build_impact_envelope(
        shown,
        post_filter_count,
        truncated.max(usize::from(depth_limited)),
        budget_exhausted,
    );
    let target_signature = target.representative.signature.clone();
    let mut declarations = DeclarationSources::default();
    let target_parameters = declarations.parameters(store, &target.representative)?;

    let mut callers = Vec::new();
    // Each caller file is read once, however many of its call sites are shown,
    // and only up to the last shown line; only the shown lines are retained.
    let mut wanted_lines: HashMap<&str, BTreeSet<usize>> = HashMap::new();
    for site in &visible_sites {
        wanted_lines
            .entry(site.caller.file.as_str())
            .or_default()
            .insert(site.line.saturating_sub(1) as usize);
    }
    // Stored call positions are only meaningful for the content indexed.
    let mut stale_files = HashSet::new();
    let mut source_lines = HashMap::new();
    for (file, wanted) in wanted_lines {
        let path = store.project_root().join(file);
        if !file_matches_store(store, file, &path)? {
            stale_files.insert(file.to_string());
            continue;
        }
        source_lines.insert(file.to_string(), read_source_lines_at(&path, &wanted));
    }
    for site in visible_sites {
        let lines = source_lines.get(&site.caller.file).and_then(Option::as_ref);
        let stale = stale_files.contains(&site.caller.file);
        let root = root_kinds
            .get(&(site.caller.file.clone(), site.caller.symbol.clone()))
            .copied()
            .flatten();
        callers.push(StoreImpactCaller {
            relation: (site.kind == "callback_ref").then_some("callback_reference"),
            caller_symbol: site.caller.symbol.clone(),
            caller_file: site.caller.file.clone(),
            line: site.line,
            signature: site.caller.signature.clone(),
            root,
            attribute: (root == Some(RootKind::Attribute))
                .then(|| site.caller.entry.entry_attribute.clone())
                .flatten(),
            call_expression: lines
                .and_then(|lines| lines.get(&(site.line.saturating_sub(1) as usize)))
                .cloned(),
            parameters: declarations.parameters(store, &site.caller)?,
            approximate: if stale {
                Some(true)
            } else {
                edge_approximate(&site)
            },
            resolved_by: edge_resolved_by(&site),
        });
    }
    callers.sort_by(|left, right| {
        left.caller_file
            .cmp(&right.caller_file)
            .then(left.line.cmp(&right.line))
    });

    let mut incomplete = receiver_note(
        store,
        &target.representative,
        post_filter_count,
        include_tests,
    )?;
    if budget_exhausted {
        if let Some(note) = &mut incomplete {
            note.incomplete_reason.push_str("; ");
            note.incomplete_reason.push_str(IMPACT_BUDGET_NOTE);
        } else {
            incomplete = Some(StoreIncompleteNote {
                complete: false,
                unresolved_call_sites: 0,
                incomplete_reason: IMPACT_BUDGET_NOTE.to_string(),
            });
        }
    }
    let mut hub_summary = hub_summary;
    if budget_exhausted {
        if let Some(summary) = &mut hub_summary {
            summary.counts_are_lower_bounds = true;
            summary.message = IMPACT_BUDGET_NOTE.to_string();
        }
    }
    let result = StoreImpactResult {
        counts_are_lower_bounds: budget_exhausted,
        callback_dependencies,
        callback_reference_label: (callback_dependencies > 0).then_some(CALLBACK_REFERENCE_LABEL),
        test_filter_note,
        incomplete,
        symbol: target.representative.symbol,
        file: target.representative.file,
        signature: target_signature,
        parameters: target_parameters,
        total_affected,
        hidden_test_callers: if include_tests { 0 } else { hidden_tests },
        affected_files,
        callers,
        root_counts: root_tally.counts(),
        hub_summary,
        depth_limited,
        truncated,
        sites_list_envelope,
    };
    Ok((result, expansions))
}

#[cfg(test)]
thread_local! {
    static TRACE_ENDPOINT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn trace_endpoint_key(node: &StoreNode) -> (String, String) {
    #[cfg(test)]
    TRACE_ENDPOINT_READS.with(|count| count.set(count.get() + 1));
    (node.file.clone(), node.symbol.clone())
}

pub fn trace_to_result(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    max_depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreTraceToResult> {
    trace_to_result_with_budget(
        store,
        file,
        symbol,
        max_depth,
        include_tests,
        TRACE_TO_EXPANSION_BUDGET,
    )
    .map(|(result, _)| result)
}

/// Follows callers from the symbol until each path reaches a root (a
/// function no caller in the repository calls), the depth limit, or a
/// function whose callers are all already on the path. Every path that
/// reaches a root is a complete path, labelled with the root's kind; an
/// exported function a caller reaches stays inside the path. The walk stops
/// after `expansion_budget` paths have been extended, and then reports its
/// counts as lower bounds.
fn trace_to_result_with_budget(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    max_depth: usize,
    include_tests: bool,
    expansion_budget: usize,
) -> StoreAdapterResult<(StoreTraceToResult, usize)> {
    let target = resolve_symbol_query(store, file, symbol)?;
    let effective_max = if max_depth == 0 { 10 } else { max_depth };
    let mut roots = Roots::for_read(store);
    let mut root_tally = RootTally::default();

    let initial = vec![TraceElem {
        node: target.representative.clone(),
        edge: EdgeMarker::default(),
        caller_is_test: None,
    }];
    let mut retained_paths = Vec::new();
    let mut total_paths = 0usize;
    let mut hidden_tests = 0usize;
    let mut queue = vec![(initial, 0usize)];
    let mut max_depth_reached = false;
    let mut truncated_paths = 0usize;
    let mut expansions = 0usize;
    let mut budget_exhausted = false;
    let mut callers_by_symbol: HashMap<(String, String), Vec<StoreCallSite>> = HashMap::new();
    let mut pending_endpoints = BTreeSet::new();

    'traversal: while let Some((path, depth)) = queue.pop() {
        if expansions >= expansion_budget {
            budget_exhausted = true;
            break;
        }
        expansions += 1;
        let Some(current) = path.last() else {
            continue;
        };
        let caller_key = trace_endpoint_key(&current.node);
        if !callers_by_symbol.contains_key(&caller_key) {
            // Track unfetched endpoints when pushing paths, instead of
            // rescanning every pending path on each adjacency miss.
            let mut wanted = std::mem::take(&mut pending_endpoints);
            wanted.insert(caller_key.clone());
            let wanted = wanted.into_iter().collect::<Vec<_>>();
            let mut fetched = store.direct_callers_for_symbols(&wanted)?;
            for key in wanted {
                let callers = dedup_call_sites(
                    fetched
                        .remove(&key)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|site| site.kind == "call")
                        .collect(),
                );
                callers_by_symbol.insert(key, callers);
            }
        }
        let callers = callers_by_symbol
            .get(&caller_key)
            .expect("trace caller cache populated above");
        // A root ends the path, at the depth limit too: its callers were
        // fetched with the rest of the frontier.
        if callers.iter().all(|site| calls_itself(site, &current.node)) {
            let root = roots.kind(&current.node, current.caller_is_test);
            total_paths = total_paths.saturating_add(1);
            let from_test = root == RootKind::Test;
            if from_test {
                hidden_tests = hidden_tests.saturating_add(1);
            }
            if include_tests || !from_test {
                root_tally.add(root, &current.node);
                retain_trace_path(&mut retained_paths, store_trace_path(&path, root));
            }
            continue;
        }
        if depth >= effective_max {
            max_depth_reached = true;
            truncated_paths += 1;
            continue;
        }

        let mut has_new_path = false;
        for site in callers {
            if path.iter().any(|elem| {
                elem.node.file == site.caller.file && elem.node.symbol == site.caller.symbol
            }) {
                continue;
            }
            has_new_path = true;
            let mut next_path = path.clone();
            if let Some(current) = next_path.last_mut() {
                current.edge = edge_marker(site);
            }
            next_path.push(TraceElem {
                node: site.caller.clone(),
                edge: EdgeMarker::default(),
                caller_is_test: site.caller_is_test,
            });
            // Reserve at most one future expansion slot per queued path. This
            // bounds queue memory as well as the number of paths actually popped.
            if expansions.saturating_add(queue.len()) >= expansion_budget {
                budget_exhausted = true;
                break 'traversal;
            }
            // Callers at the depth limit are fetched too, to tell a root
            // there from a path the limit cuts.
            let key = trace_endpoint_key(&site.caller);
            if !callers_by_symbol.contains_key(&key) {
                pending_endpoints.insert(key);
            }
            queue.push((next_path, depth + 1));
        }
        if !has_new_path {
            // Every caller is already on the path: a cycle.
            truncated_paths += 1;
        }
    }

    retained_paths.sort_by(trace_path_order);
    let summarize = budget_exhausted || total_paths > HUB_SUMMARY_THRESHOLD;
    let paths = if summarize {
        dedup_paths_for_summary(retained_paths)
            .into_iter()
            .take(HUB_SUMMARY_LIMIT)
            .collect::<Vec<_>>()
    } else {
        retained_paths
    };
    let hub_summary = if summarize {
        Some(if budget_exhausted {
            lower_bound_trace_summary(total_paths, hidden_tests, paths.len(), include_tests)
        } else if include_tests {
            included_summary("paths", total_paths, hidden_tests, paths.len())
        } else {
            test_hidden_summary("paths", total_paths, hidden_tests, paths.len())
        })
    } else {
        None
    };

    let (unresolved_callers, incomplete_reason) =
        unresolved_root_callers(store, &target.representative, &paths, include_tests)?;
    let complete = (unresolved_callers.is_some() || incomplete_reason.is_some()).then_some(false);

    Ok((
        StoreTraceToResult {
            complete,
            unresolved_callers,
            incomplete_reason,
            target_symbol: target.representative.symbol,
            target_file: target.representative.file,
            total_paths,
            total_paths_is_lower_bound: budget_exhausted,
            hub_summary,
            paths,
            root_counts: root_tally.counts(),
            max_depth_reached,
            truncated_paths,
        },
        expansions,
    ))
}

/// Calls that could not be resolved but name a function one of `paths` ends
/// at with no caller found: the sites when it is the traced symbol itself, a
/// counting line for any other root.
fn unresolved_root_callers(
    store: &impl CallGraphRead,
    target: &StoreNode,
    paths: &[StoreTracePath],
    include_tests: bool,
) -> StoreAdapterResult<(Option<StoreUnresolvedCallers>, Option<String>)> {
    let mut of_target = None;
    let mut lines = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        let Some(root) = path
            .hops
            .first()
            .filter(|_| path.root == RootKind::NoCallerFound)
        else {
            continue;
        };
        if path.hops.len() == 1 {
            of_target = unresolved_callers_named(store, target, include_tests)?;
            continue;
        }
        let Some(root) = resolve_exact_symbol(store, &root.file, &root.symbol, None)? else {
            continue;
        };
        let root = root.representative;
        if seen.insert((root.name.clone(), root.lang)) {
            lines.extend(
                named_callers_note(store, &root, include_tests)?.map(|note| note.incomplete_reason),
            );
        }
    }
    Ok((of_target, (!lines.is_empty()).then(|| lines.join("\n"))))
}

pub fn ensure_symbol_resolves(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
) -> StoreAdapterResult<()> {
    resolve_symbol_query(store, file, symbol).map(|_| ())
}

pub fn trace_to_symbol_candidates(
    store: &impl CallGraphRead,
    to_symbol: &str,
) -> StoreAdapterResult<Vec<TraceToSymbolCandidate>> {
    store.trace_to_symbol_candidates(to_symbol)
}

pub fn trace_to_symbol_result(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    to_symbol: &str,
    to_file: Option<&Path>,
    max_depth: usize,
    include_tests: bool,
) -> StoreAdapterResult<StoreTraceToSymbolResult> {
    let origin = resolve_symbol_query(store, file, symbol)?;
    let target_file = to_file.map(|path| relative_file(store, path)).transpose()?;
    let effective_max = if max_depth == 0 {
        10
    } else {
        max_depth.min(16)
    };

    let start_hop = trace_to_symbol_hop(&origin.representative);
    if trace_to_symbol_matches_target(
        &origin.representative.file,
        &origin.representative.symbol,
        to_symbol,
        target_file.as_deref(),
    ) {
        return Ok(StoreTraceToSymbolResult {
            path: Some(vec![start_hop]),
            complete: true,
            reason: None,
            unresolved_callers: None,
        });
    }

    let mut queue = VecDeque::new();
    queue.push_back((
        origin.representative.file.clone(),
        origin.representative.symbol.clone(),
        vec![start_hop],
        0usize,
    ));
    let mut visited = HashSet::new();
    visited.insert((
        origin.representative.file.clone(),
        origin.representative.symbol.clone(),
    ));
    let mut max_depth_exhausted = false;

    while !queue.is_empty() {
        let frontier_len = queue.len();
        let frontier = queue
            .iter()
            .take(frontier_len)
            .map(|(file, symbol, _, _)| (file.clone(), symbol.clone()))
            .collect::<Vec<_>>();
        let mut calls_by_symbol = store.outgoing_calls_for_symbols(&frontier)?;

        // Process the fetched frontier in the original queue order. Later-discovered
        // edges must not overtake shorter paths found by breadth-first traversal.
        for _ in 0..frontier_len {
            let Some((current_file, current_symbol, path, depth)) = queue.pop_front() else {
                break;
            };
            let mut calls = calls_by_symbol
                .remove(&(current_file.clone(), current_symbol.clone()))
                .unwrap_or_default();
            if current_symbol.ends_with('!') {
                for node in store.nodes_for_stored(&current_file, &current_symbol)? {
                    calls.extend(macro_template_calls(store, &node)?.0);
                }
            }
            let callees = forward_resolved_callees(calls);

            if depth >= effective_max {
                // Hidden test callees would never be traversed, so they cannot
                // make an unfinished search incomplete either.
                if callees.iter().any(|(node, _)| {
                    (include_tests || !is_test_file(&node.file))
                        && !visited.contains(&(node.file.clone(), node.symbol.clone()))
                }) {
                    max_depth_exhausted = true;
                }
                continue;
            }

            for (callee, edge) in callees {
                if !include_tests && is_test_file(&callee.file) {
                    continue;
                }
                if !visited.insert((callee.file.clone(), callee.symbol.clone())) {
                    continue;
                }
                let mut next_path = path.clone();
                next_path.push(trace_to_symbol_hop_with_edge(&callee, edge));
                if trace_to_symbol_matches_target(
                    &callee.file,
                    &callee.symbol,
                    to_symbol,
                    target_file.as_deref(),
                ) {
                    return Ok(StoreTraceToSymbolResult {
                        path: Some(next_path),
                        complete: true,
                        reason: None,
                        unresolved_callers: None,
                    });
                }
                queue.push_back((callee.file, callee.symbol, next_path, depth + 1));
            }
        }
    }

    // A search the depth limit cut is incomplete already.
    let unresolved_callers = if max_depth_exhausted {
        None
    } else {
        unresolved_calls_reached(store, &visited, to_symbol)?
    };
    let reason = if max_depth_exhausted {
        "max_depth_exhausted"
    } else if unresolved_callers.is_some() {
        "unresolved_call"
    } else {
        "no_path_found"
    };
    Ok(StoreTraceToSymbolResult {
        path: None,
        complete: !max_depth_exhausted && unresolved_callers.is_none(),
        reason: Some(reason.to_string()),
        unresolved_callers,
    })
}

/// Calls in the `reached` functions that could not be resolved but name
/// `to_symbol`: any of them could complete a path to it. Other unresolved
/// calls say nothing about this target, and nearly every function has some.
fn unresolved_calls_reached(
    store: &impl CallGraphRead,
    reached: &HashSet<(String, String)>,
    to_symbol: &str,
) -> StoreAdapterResult<Option<StoreUnresolvedCallers>> {
    let name = unqualified_name(to_symbol);
    // Ordered by file and position. A call is stored for every symbol around
    // it; one of them is its caller.
    let mut calls = BTreeMap::<(String, usize, usize), StoreUnresolvedCall>::new();
    let mut keep = |call: StoreUnresolvedCall| {
        let kept = calls
            .entry((call.caller.file.clone(), call.byte_start, call.byte_end))
            .or_insert_with(|| call.clone());
        if caller_rank(&call.caller) < caller_rank(&kept.caller) {
            *kept = call;
        }
    };
    let reached = reached.iter().cloned().collect::<Vec<_>>();
    store
        .unresolved_calls_named(&reached, name)?
        .into_iter()
        .for_each(&mut keep);
    for (file, symbol) in &reached {
        if !symbol.ends_with('!') {
            continue;
        }
        for node in store.nodes_for_stored(file, symbol)? {
            if node.symbol == *symbol {
                macro_template_calls(store, &node)?
                    .1
                    .into_iter()
                    .filter(|call| call_is_named(&call.symbol, name))
                    .for_each(&mut keep);
            }
        }
    }
    let total = calls.len();
    let sites = calls
        .into_values()
        .take(UNRESOLVED_CALLER_SITES_LIMIT)
        .map(|call| StoreUnresolvedCallerSite {
            file: call.caller.file,
            line: call.line,
            calling_function: Some(call.caller.symbol),
        })
        .collect();
    Ok(StoreUnresolvedCallers::new(name, total, sites))
}

struct AssignmentInfo {
    binding: String,
    hop_variable: String,
    line: u32,
    approximate: bool,
    stop_after_hop: bool,
}

pub fn trace_data_result(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
    expression: &str,
    max_depth: usize,
    symbol_cache: SharedSymbolCache,
) -> StoreAdapterResult<callgraph::TraceDataResult> {
    let origin_path = absolute_file(store, file);
    let origin_file = relative_file(store, &origin_path)?;
    let origin_symbol = resolve_symbol_query_with_cache(&origin_path, symbol, &symbol_cache)?;

    let mut hops = Vec::new();
    let mut depth_limited = false;
    let mut visited = HashSet::new();
    let trace_files = TraceFileFacts::default();
    trace_data_inner(
        store,
        &symbol_cache,
        &trace_files,
        &origin_path,
        &origin_symbol,
        expression,
        false,
        max_depth,
        0,
        &mut hops,
        &mut depth_limited,
        &mut visited,
    )?;

    Ok(callgraph::TraceDataResult {
        expression: expression.to_string(),
        origin_file,
        origin_symbol,
        hops,
        depth_limited,
    })
}

/// Source, tree and symbols of each file one `trace_data` request walks.
/// Hops that return to a file (local calls, or several parameters flowing
/// into the same callee) reuse them instead of reading and parsing again.
#[derive(Default)]
struct TraceFileFacts {
    files: std::cell::RefCell<HashMap<PathBuf, Option<Rc<TraceFile>>>>,
}

struct TraceFile {
    source: String,
    content_hash: blake3::Hash,
    tree: tree_sitter::Tree,
    symbols: Vec<Symbol>,
    lang: crate::parser::LangId,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TRACE_FILE_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl TraceFileFacts {
    /// The parsed file, or None for a language without a grammar.
    fn load(&self, file: &Path) -> StoreAdapterResult<Option<Rc<TraceFile>>> {
        if let Some(cached) = self.files.borrow().get(file) {
            return Ok(cached.clone());
        }
        if aft_base::cloud_files::require_local(file)
            .is_err_and(|error| aft_base::cloud_files::is_cloud_only_error(&error))
        {
            return Ok(None);
        }
        let source = aft_base::call_places::read_to_string(file)?;
        let parsed = match detect_language_from_source(file, &source).or_else(|| {
            crate::parser::dynamic_language_for_extension(file, cfg!(feature = "wasm-grammars"))
        }) {
            Some(lang) => {
                #[cfg(test)]
                TRACE_FILE_PARSES.with(|count| count.set(count.get() + 1));
                let (tree, lang) = parse_resolved_source(file, &source, lang)?;
                let symbols = extract_symbols_from_tree(&source, &tree, lang)?;
                Some(Rc::new(TraceFile {
                    content_hash: crate::cache_freshness::hash_bytes(source.as_bytes()),
                    source,
                    tree,
                    symbols,
                    lang,
                }))
            }
            None => None,
        };
        self.files
            .borrow_mut()
            .insert(file.to_path_buf(), parsed.clone());
        Ok(parsed)
    }
}

#[allow(clippy::too_many_arguments)]
fn trace_data_inner(
    store: &impl CallGraphRead,
    symbol_cache: &SharedSymbolCache,
    files: &TraceFileFacts,
    file: &Path,
    symbol: &str,
    tracking_name: &str,
    tracking_approximate: bool,
    max_depth: usize,
    current_depth: usize,
    hops: &mut Vec<callgraph::DataFlowHop>,
    depth_limited: &mut bool,
    visited: &mut HashSet<(String, String, String, bool)>,
) -> StoreAdapterResult<()> {
    let rel_file = relative_file(store, file)?;
    let visit_key = (
        rel_file.clone(),
        symbol.to_string(),
        tracking_name.to_string(),
        tracking_approximate,
    );
    if visited.contains(&visit_key) {
        return Ok(());
    }
    visited.insert(visit_key);

    let current = resolve_exact_symbol(store, &rel_file, symbol, None)?
        .ok_or_else(|| CallGraphStoreError::StaleFiles(vec![rel_file.clone()]))?;
    let current_calls = trace_forward_calls_for_nodes(store, &current.nodes)?;

    // Parse the current source for body walks and use the store only for
    // cross-hop call facts.
    let Some(facts) = files.load(file)? else {
        return Ok(());
    };
    let source = &facts.source;
    let tree = &facts.tree;
    let sym_info = facts
        .symbols
        .iter()
        .find(|candidate| {
            symbol_identity_from_cache(candidate) == symbol || candidate.name == symbol
        })
        .ok_or_else(|| CallGraphStoreError::StaleFiles(vec![rel_file.clone()]))?;

    let body_start = line_col_to_byte(source, sym_info.range.start_line, sym_info.range.start_col);
    let body_end = line_col_to_byte(source, sym_info.range.end_line, sym_info.range.end_col);
    let Some(body_node) = find_node_covering_range(tree.root_node(), body_start, body_end) else {
        return Ok(());
    };

    // An unindexed edit invalidates stored call offsets. Name-only matching
    // can still trace the current body, but cannot claim exact attribution.
    let stale = !content_matches_store(store, &rel_file, facts.content_hash)?;
    let current_calls = if stale { Vec::new() } else { current_calls };
    // Deeper in the trace the name is a parameter. The one asked for can be a
    // local, whose declaration starts its life instead of ending it.
    let definition = (current_depth == 0)
        .then(|| local_definition(body_node, source, tracking_name))
        .flatten();
    let callback = (current_depth == 0 && definition.is_none())
        .then(|| callback_with_parameter(body_node, source, tracking_name))
        .flatten();
    let mut tracked =
        TrackedBindings::with_origin(tracking_name, tracking_approximate || stale, definition);
    if let Some(callback) = callback {
        tracked.follow_callback_parameter(callback, tracking_name);
    }
    walk_for_data_flow(
        store,
        symbol_cache,
        files,
        body_node,
        source,
        facts.lang,
        &current_calls,
        &mut tracked,
        symbol,
        &rel_file,
        max_depth,
        current_depth,
        false,
        false,
        hops,
        depth_limited,
        visited,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_for_data_flow(
    store: &impl CallGraphRead,
    symbol_cache: &SharedSymbolCache,
    files: &TraceFileFacts,
    node: Node<'_>,
    source: &str,
    lang: crate::parser::LangId,
    current_calls: &[TraceForwardCall],
    tracked: &mut TrackedBindings,
    symbol: &str,
    rel_file: &str,
    max_depth: usize,
    current_depth: usize,
    control_flow_uncertain: bool,
    origin_function_seen: bool,
    hops: &mut Vec<callgraph::DataFlowHop>,
    depth_limited: &mut bool,
    visited: &mut HashSet<(String, String, String, bool)>,
) -> StoreAdapterResult<()> {
    let kind = node.kind();
    let luau_assignment = lang == crate::parser::LangId::Luau
        && matches!(kind, "local_variable_declaration" | "assignment_statement");
    if luau_assignment && luau_assignment_pair(node).is_none() {
        // Calls on the right use the pre-assignment bindings even when field,
        // index or parallel targets cannot be attributed to a plain binding.
        if let Some(values) = find_child_by_kind(node, "expression_list") {
            walk_for_data_flow(
                store,
                symbol_cache,
                files,
                values,
                source,
                lang,
                current_calls,
                tracked,
                symbol,
                rel_file,
                max_depth,
                current_depth,
                control_flow_uncertain,
                origin_function_seen,
                hops,
                depth_limited,
                visited,
            )?;
        }
        // A parallel assignment cannot be traced to its individual values.
        // An old value survives only if the assignment might not run.
        if kind == "assignment_statement" {
            for (name, _) in crate::luau::assignment_pairs(node) {
                tracked.overwrite(&trace_node_text(name, source), control_flow_uncertain);
            }
        } else {
            for name in luau_declared_names(node, source) {
                tracked.shadow(&name);
            }
        }
        tracked.pass(
            node,
            control_flow_uncertain && kind == "assignment_statement",
        );
        return Ok(());
    }
    let is_var_decl = matches!(
        kind,
        "variable_declarator"
            | "assignment_expression"
            | "augmented_assignment_expression"
            | "assignment"
            | "let_declaration"
            | "short_var_declaration"
    );

    let mut carried = None;
    if is_var_decl || luau_assignment {
        if let Some(assignment) = extract_assignment_info(node, source, tracked, luau_assignment) {
            let approximate = assignment.approximate || control_flow_uncertain;
            hops.push(callgraph::DataFlowHop {
                file: rel_file.to_string(),
                symbol: symbol.to_string(),
                variable: assignment.hop_variable,
                line: assignment.line,
                flow_type: "assignment".to_string(),
                approximate,
            });
            if assignment.stop_after_hop {
                tracked.assign(
                    node,
                    source,
                    Some((assignment.binding, approximate)),
                    control_flow_uncertain,
                );
                return Ok(());
            }
            carried = Some((assignment.binding, approximate));
        }
    }

    if kind == "call_expression"
        || kind == "call"
        || kind == "macro_invocation"
        || (lang == crate::parser::LangId::Luau && kind == "function_call")
    {
        check_call_for_data_flow(
            store,
            symbol_cache,
            files,
            node,
            source,
            current_calls,
            tracked,
            symbol,
            rel_file,
            max_depth,
            current_depth,
            hops,
            depth_limited,
            visited,
        )?;
    }

    let is_function = is_function(node)
        || (lang == crate::parser::LangId::Luau
            && matches!(kind, "local_function_declaration" | "function_definition"));
    let nested_function = is_function && origin_function_seen;
    let descendants_uncertain = control_flow_uncertain || nested_function;
    let descendants_origin_function_seen = origin_function_seen || is_function;
    let scoped = declaration_scope(kind) || nested_function;
    if scoped {
        tracked.enter_block();
    }
    let mut cursor = node.walk();
    let mut parameters_shadowed = false;
    if cursor.goto_first_child() {
        loop {
            let field = cursor.field_name();
            // Python defaults run outside the function. JavaScript and
            // TypeScript defaults already see the parameter scope.
            if nested_function
                && !parameters_shadowed
                && (field == Some("body")
                    || (matches!(field, Some("parameter" | "parameters"))
                        && matches!(
                            lang,
                            crate::parser::LangId::JavaScript
                                | crate::parser::LangId::TypeScript
                                | crate::parser::LangId::Tsx
                        )))
            {
                tracked.shadow_parameters(node, source);
                parameters_shadowed = true;
            }
            walk_for_data_flow(
                store,
                symbol_cache,
                files,
                cursor.node(),
                source,
                lang,
                current_calls,
                tracked,
                symbol,
                rel_file,
                max_depth,
                current_depth,
                descendants_uncertain || conditional_flow_child(kind, field),
                descendants_origin_function_seen,
                hops,
                depth_limited,
                visited,
            )?;
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    if scoped {
        tracked.leave_block();
    }
    // The right side ran with the bindings from before this node.
    if is_var_decl || luau_assignment {
        tracked.assign(node, source, carried, control_flow_uncertain);
    }
    tracked.leave_function(node);
    Ok(())
}

fn extract_assignment_info(
    node: Node<'_>,
    source: &str,
    tracked: &TrackedBindings,
    luau_assignment: bool,
) -> Option<AssignmentInfo> {
    let kind = node.kind();
    let line = node.start_position().row as u32 + 1;

    let (name_node, value_node) = if luau_assignment {
        luau_assignment_pair(node)?
    } else {
        match kind {
            "variable_declarator" => (
                node.child_by_field_name("name")?,
                node.child_by_field_name("value")?,
            ),
            "assignment_expression" | "augmented_assignment_expression" | "assignment" => (
                node.child_by_field_name("left")?,
                node.child_by_field_name("right")?,
            ),
            "let_declaration" | "short_var_declaration" => (
                node.child_by_field_name("pattern")
                    .or_else(|| node.child_by_field_name("left"))?,
                node.child_by_field_name("value")
                    .or_else(|| node.child_by_field_name("right"))?,
            ),
            _ => return None,
        }
    };

    let binding = trace_node_text(name_node, source);
    if name_node.kind() == "object_pattern" || name_node.kind() == "array_pattern" {
        tracked_reference_approximation(value_node, source, tracked)?;
        return Some(AssignmentInfo {
            binding: binding.clone(),
            hop_variable: binding,
            line,
            approximate: true,
            stop_after_hop: true,
        });
    }

    let source_approximate = if kind == "augmented_assignment_expression" {
        merge_reference_approximation(
            tracked_reference_approximation(name_node, source, tracked),
            tracked_reference_approximation(value_node, source, tracked),
        )?
    } else {
        tracked_reference_approximation(value_node, source, tracked)?
    };

    Some(AssignmentInfo {
        binding: binding.clone(),
        hop_variable: binding,
        line,
        approximate: source_approximate,
        stop_after_hop: false,
    })
}

fn luau_assignment_pair(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    match node.kind() {
        "local_variable_declaration" => crate::luau::local_pair(node),
        "assignment_statement" => crate::luau::single_assignment_pair(node),
        _ => None,
    }
}

fn merge_reference_approximation(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left && right),
        (Some(approximate), None) | (None, Some(approximate)) => Some(approximate),
        (None, None) => None,
    }
}

fn tracked_reference_approximation(
    node: Node<'_>,
    source: &str,
    tracked: &TrackedBindings,
) -> Option<bool> {
    let mut approximation = if is_identifier_reference(node) {
        tracked.approximation(&trace_node_text(node, source))
    } else {
        None
    };

    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            approximation = merge_reference_approximation(
                approximation,
                tracked_reference_approximation(cursor.node(), source, tracked),
            );
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    approximation
}

fn is_identifier_reference(node: Node<'_>) -> bool {
    if !matches!(
        node.kind(),
        "identifier" | "simple_identifier" | "variable_name" | "shorthand_property_identifier"
    ) {
        return false;
    }

    let Some(parent) = node.parent() else {
        return true;
    };
    // `config::load` names a module or a type and what is in it, even while a
    // variable is called `config` or `load`.
    if matches!(
        parent.kind(),
        "scoped_identifier" | "scoped_type_identifier"
    ) {
        return false;
    }
    // Rust macro names, unlike their arguments, do not read value bindings.
    !["property", "attribute", "field", "macro"]
        .iter()
        .any(|field| {
            parent
                .child_by_field_name(field)
                .is_some_and(|child| child.id() == node.id())
        })
}

fn conditional_flow_child(kind: &str, field: Option<&str>) -> bool {
    // Rust evaluates these operands before choosing an arm or deciding
    // whether the loop body will run. An overwrite there cannot be skipped.
    if matches!(
        (kind, field),
        ("if_expression" | "while_expression", Some("condition"))
            | ("match_expression" | "for_expression", Some("value"))
    ) {
        return false;
    }
    matches!(
        kind,
        "if_statement"
            | "if_expression"
            | "else_clause"
            | "conditional_expression"
            | "ternary_expression"
            | "switch_statement"
            | "switch_expression"
            | "expression_switch_statement"
            | "type_switch_statement"
            | "select_statement"
            | "match_expression"
            | "match_statement"
            | "when_expression"
            | "for_statement"
            | "for_expression"
            | "for_in_statement"
            | "for_each_statement"
            | "while_statement"
            | "while_expression"
            | "loop_expression"
            | "do_statement"
            | "try_statement"
            | "catch_clause"
            | "finally_clause"
            | "if"
            | "unless"
            | "if_modifier"
            | "unless_modifier"
            | "case"
            | "for"
            | "while"
            | "until"
            | "while_modifier"
            | "until_modifier"
    )
}

fn function_container(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "lambda"
            | "lambda_expression"
            | "closure_expression"
    )
}

#[allow(clippy::too_many_arguments)]
fn check_call_for_data_flow(
    store: &impl CallGraphRead,
    symbol_cache: &SharedSymbolCache,
    files: &TraceFileFacts,
    node: Node<'_>,
    source: &str,
    current_calls: &[TraceForwardCall],
    tracked: &TrackedBindings,
    symbol: &str,
    rel_file: &str,
    max_depth: usize,
    current_depth: usize,
    hops: &mut Vec<callgraph::DataFlowHop>,
    depth_limited: &mut bool,
    visited: &mut HashSet<(String, String, String, bool)>,
) -> StoreAdapterResult<()> {
    let args_node =
        find_child_by_kind(node, "arguments").or_else(|| find_child_by_kind(node, "argument_list"));
    let Some(args_node) = args_node else {
        return Ok(());
    };

    let arguments = flow_arguments(args_node, source, tracked, symbol, rel_file, hops);
    if arguments.is_empty() {
        return Ok(());
    }

    let matched_call = current_calls
        .iter()
        .find(|call| call.matches_position(node.start_byte(), node.end_byte()));

    match matched_call {
        Some(TraceForwardCall::Resolved(site)) => {
            let Some(target) = trace_target_node(store, site)? else {
                return Ok(());
            };
            // Every followed hop, same-file ones included, spends depth;
            // otherwise a chain of local calls would ignore the limit.
            if current_depth + 1 > max_depth {
                *depth_limited = true;
                return Ok(());
            }
            let target_file = store.project_root().join(&target.file);
            // The incoming hop uses the stored parameter name and location.
            // Check the destination's parsed content before emitting that hop,
            // not only when the recursive body walk starts afterwards.
            let target_facts = files.load(&target_file)?;
            let target_stale = match &target_facts {
                Some(facts) => !content_matches_store(store, &target.file, facts.content_hash)?,
                None => false,
            };
            let params = declared_parameters(
                &target,
                target_facts.as_deref().map(|facts| facts.source.as_str()),
            );
            let passes_receiver = passes_receiver_as_argument(node, source, &target);
            for argument in &arguments {
                let Some(param_name) = params
                    .as_ref()
                    .and_then(|params| argument.parameter(params, passes_receiver))
                else {
                    // The value goes into the call, but which parameter takes
                    // it is unknown.
                    push_unresolved_parameter_hops(
                        hops,
                        rel_file,
                        &target.symbol,
                        std::slice::from_ref(argument),
                        node,
                    );
                    continue;
                };
                let approximate = argument.approximate || target_stale;
                hops.push(callgraph::DataFlowHop {
                    file: target.file.clone(),
                    symbol: target.symbol.clone(),
                    variable: param_name.to_string(),
                    line: target.line,
                    flow_type: "parameter".to_string(),
                    approximate,
                });
                trace_data_inner(
                    store,
                    symbol_cache,
                    files,
                    &target_file,
                    &target.symbol,
                    param_name,
                    approximate,
                    max_depth,
                    current_depth + 1,
                    hops,
                    depth_limited,
                    visited,
                )?;
            }
        }
        Some(TraceForwardCall::Unresolved(call)) => {
            push_unresolved_parameter_hops(hops, rel_file, &call.symbol, &arguments, node);
        }
        // A call into a file the request may not read is shown the way a
        // call nothing resolves is, so the hop does not reveal the target.
        Some(TraceForwardCall::Omitted { .. }) | None => {
            let (_full_callee, short_callee) = extract_callee_names(node, source);
            if let Some(callee_name) = short_callee {
                push_unresolved_parameter_hops(hops, rel_file, &callee_name, &arguments, node);
            }
        }
    }

    Ok(())
}

/// An argument whose value is a tracked binding.
struct FlowArgument {
    slot: ArgumentSlot,
    /// The tracked binding.
    binding: String,
    approximate: bool,
}

enum ArgumentSlot {
    Position(usize),
    Keyword(String),
}

impl FlowArgument {
    /// The parameter that receives this argument. `passes_receiver` says the
    /// first argument is the object the method is called on.
    fn parameter<'a>(
        &self,
        params: &'a callgraph::ParameterList,
        passes_receiver: bool,
    ) -> Option<&'a str> {
        let receiver = params.receiver.as_deref().filter(|_| passes_receiver);
        match &self.slot {
            ArgumentSlot::Position(position) => receiver
                .into_iter()
                .chain(params.names.iter().map(String::as_str))
                .nth(*position),
            ArgumentSlot::Keyword(keyword) => params
                .names
                .iter()
                .map(String::as_str)
                .find(|name| name == keyword),
        }
    }
}

/// The arguments of a call that pass a tracked binding, plain or borrowed. A
/// tracked value spread into the arguments has no single parameter: it gets
/// its own approximate hop here.
fn flow_arguments(
    args_node: Node<'_>,
    source: &str,
    tracked: &TrackedBindings,
    symbol: &str,
    rel_file: &str,
    hops: &mut Vec<callgraph::DataFlowHop>,
) -> Vec<FlowArgument> {
    let mut arguments = Vec::new();
    let mut position = 0usize;
    let mut position_uncertain = false;
    for child in args_node.children(&mut args_node.walk()) {
        // A comment between arguments is not one.
        if child.is_extra() || matches!(child.kind(), "(" | ")" | ",") {
            continue;
        }
        if matches!(
            child.kind(),
            "spread_element" | "list_splat" | "dictionary_splat" | "variadic_argument"
        ) {
            if tracked_reference_approximation(child, source, tracked).is_some() {
                hops.push(callgraph::DataFlowHop {
                    file: rel_file.to_string(),
                    symbol: symbol.to_string(),
                    variable: trace_node_text(child, source),
                    line: child.start_position().row as u32 + 1,
                    flow_type: "parameter".to_string(),
                    approximate: true,
                });
            }
            position += 1;
            // It can fill any number of parameters before the next argument.
            position_uncertain = true;
            continue;
        }
        let keyword = (child.kind() == "keyword_argument")
            .then(|| {
                Some((
                    child.child_by_field_name("name")?,
                    child.child_by_field_name("value")?,
                ))
            })
            .flatten();
        let (slot, value) = match keyword {
            Some((name, value)) => (ArgumentSlot::Keyword(trace_node_text(name, source)), value),
            None => {
                position += 1;
                (ArgumentSlot::Position(position - 1), child)
            }
        };
        let binding = trace_node_text(borrowed_value(value, source), source);
        if let Some(approximate) = tracked.approximation(&binding) {
            let uncertain = position_uncertain && matches!(slot, ArgumentSlot::Position(_));
            arguments.push(FlowArgument {
                slot,
                binding,
                approximate: approximate || uncertain,
            });
        }
    }
    arguments
}

/// The value behind `&`, `&mut` and `*`: a reference to a binding still
/// carries its value.
fn borrowed_value<'tree>(mut node: Node<'tree>, source: &str) -> Node<'tree> {
    loop {
        let inner = match node.kind() {
            "reference_expression" => node.child_by_field_name("value"),
            "unary_expression" | "pointer_expression" => {
                let borrows = node.child(0).is_some_and(|operator| {
                    matches!(trace_node_text(operator, source).as_str(), "&" | "*")
                });
                let children = node.named_children(&mut node.walk()).collect::<Vec<_>>();
                children.last().copied().filter(|_| borrows)
            }
            _ => None,
        };
        match inner {
            Some(inner) => node = inner,
            None => return node,
        }
    }
}

/// The parameters `node` declares. The stored signature is only the
/// declaration's first line, so a list that continues below it is read from
/// `source`, the node's file.
fn declared_parameters(node: &StoreNode, source: Option<&str>) -> Option<callgraph::ParameterList> {
    let signature = node.signature.as_deref()?;
    callgraph::parameter_list(signature, node.lang).or_else(|| {
        let first_line = signature.lines().next_back()?.trim_end_matches('…');
        let source = source?;
        let from = line_col_to_byte(source, node.line.saturating_sub(1), 0);
        let declaration = from + source.get(from..)?.find(first_line)?;
        callgraph::parameter_list(&source[declaration..], node.lang)
    })
}

/// The files `impact` reads for parameter lists that continue below the stored
/// first line of a declaration, each read once. A file whose content is not
/// the one indexed is `None`: its stored lines may point elsewhere.
#[derive(Default)]
struct DeclarationSources {
    by_file: HashMap<String, Option<String>>,
}

impl DeclarationSources {
    /// The names of the parameters `node` declares; none when its list is
    /// neither in the stored signature nor readable from the indexed source.
    fn parameters(
        &mut self,
        store: &impl CallGraphRead,
        node: &StoreNode,
    ) -> StoreAdapterResult<Vec<String>> {
        let continues = matches!(node.kind.as_str(), "function" | "method")
            && node
                .signature
                .as_deref()
                .is_some_and(|text| callgraph::parameters_continue_below(text, node.lang));
        if continues && !self.by_file.contains_key(&node.file) {
            let path = store.project_root().join(&node.file);
            let source = match aft_base::cloud_files::require_local(&path)
                .and_then(|()| aft_base::call_places::read_to_string(&path))
            {
                Ok(source) => {
                    let hash = crate::cache_freshness::hash_bytes(source.as_bytes());
                    content_matches_store(store, &node.file, hash)?.then_some(source)
                }
                Err(_) => None,
            };
            self.by_file.insert(node.file.clone(), source);
        }
        let source = self
            .by_file
            .get(&node.file)
            .and_then(Option::as_deref)
            .filter(|_| continues);
        Ok(declared_parameters(node, source)
            .map(|list| list.names)
            .unwrap_or_default())
    }
}

/// Whether the call passes the object a method is called on as its first
/// argument: `Store::put(store, key)` in Rust, `Store.put(store, key)` in
/// Python and Go. Only the type before the method tells it from
/// `store.put(key)` in the latter two.
fn passes_receiver_as_argument(call: Node<'_>, source: &str, target: &StoreNode) -> bool {
    let Some(mut callee) = call.child_by_field_name("function") else {
        return false;
    };
    if callee.kind() == "generic_function" {
        callee = callee.child_by_field_name("function").unwrap_or(callee);
    }
    let object = match callee.kind() {
        "scoped_identifier" => return target.lang == crate::parser::LangId::Rust,
        "attribute" => callee.child_by_field_name("object"),
        "selector_expression" => callee.child_by_field_name("operand"),
        _ => None,
    };
    let Some(object) = object else {
        return false;
    };
    let object = trace_node_text(object, source);
    let owner = object.trim_matches(['(', ')', '*']).rsplit('.').next();
    owner.is_some() && owner == target.symbol.rsplit("::").nth(1)
}

fn push_unresolved_parameter_hops(
    hops: &mut Vec<callgraph::DataFlowHop>,
    rel_file: &str,
    callee_name: &str,
    arguments: &[FlowArgument],
    call_node: Node<'_>,
) {
    for argument in arguments {
        hops.push(callgraph::DataFlowHop {
            file: rel_file.to_string(),
            symbol: callee_name.to_string(),
            variable: argument.binding.clone(),
            line: call_node.start_position().row as u32 + 1,
            flow_type: "parameter".to_string(),
            approximate: true,
        });
    }
}

fn trace_target_node(
    store: &impl CallGraphRead,
    site: &StoreCallSite,
) -> StoreAdapterResult<Option<StoreNode>> {
    if let Some(target) = &site.target {
        return Ok(Some(target.clone()));
    }
    resolve_exact_symbol(store, &site.target_file, &site.target_symbol, None)
        .map(|resolved| resolved.map(|symbol| symbol.representative))
}

fn trace_forward_calls_for_nodes(
    store: &impl CallGraphRead,
    nodes: &[StoreNode],
) -> StoreAdapterResult<Vec<TraceForwardCall>> {
    let mut calls = Vec::new();
    for node in nodes {
        calls.extend(
            store
                .outgoing_calls_of(node)?
                .into_iter()
                .filter(|site| site.resolved_by() == TRACE_DATA_RESOLVER_PROVENANCE)
                .map(TraceForwardCall::Resolved),
        );
        calls.extend(
            store
                .resolved_self_calls_of(node)?
                .into_iter()
                .filter(|site| site.resolved_by() == TRACE_DATA_RESOLVER_PROVENANCE)
                .map(TraceForwardCall::Resolved),
        );
        calls.extend(
            store
                .unresolved_calls_of(node)?
                .into_iter()
                .map(TraceForwardCall::Unresolved),
        );
        calls.extend(
            store
                .omitted_call_spans_of(node)?
                .into_iter()
                .map(|(start, end)| TraceForwardCall::Omitted { start, end }),
        );
    }
    calls.sort_by(|left, right| {
        left.byte_start()
            .cmp(&right.byte_start())
            .then(left.byte_end().cmp(&right.byte_end()))
            .then(left.line().cmp(&right.line()))
    });
    Ok(calls)
}

fn resolve_symbol_query_with_cache(
    file: &Path,
    symbol: &str,
    symbol_cache: &SharedSymbolCache,
) -> StoreAdapterResult<String> {
    let mut parser = FileParser::with_symbol_cache(symbol_cache.clone())
        .with_dynamic_languages(cfg!(feature = "wasm-grammars"));
    let symbols = parser.extract_symbols(file)?;
    let candidates = symbol_query_candidates_from_symbols(&symbols, symbol);
    match candidates.as_slice() {
        [candidate] => Ok(candidate.clone()),
        [] => Err(AftError::SymbolNotFound {
            name: symbol.to_string(),
            file: file.display().to_string(),
        }
        .into()),
        _ => Err(AftError::AmbiguousSymbol {
            name: symbol.to_string(),
            candidates,
        }
        .into()),
    }
}

fn symbol_query_candidates_from_symbols(symbols: &[Symbol], symbol_name: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    let qualified_query = symbol_name.contains("::");

    let mut consider = |candidate: String| {
        let matches = if qualified_query {
            candidate == symbol_name
        } else {
            candidate == symbol_name || unqualified_name(&candidate) == symbol_name
        };
        if matches && seen.insert(candidate.clone()) {
            candidates.push(candidate);
        }
    };

    for symbol in symbols {
        consider(symbol_identity_from_cache(symbol));
        if symbol.exported {
            consider(symbol.name.clone());
        }
    }

    candidates.sort();
    candidates
}

fn symbol_identity_from_cache(symbol: &Symbol) -> String {
    if symbol.scope_chain.is_empty() {
        symbol.name.clone()
    } else {
        format!("{}::{}", symbol.scope_chain.join("::"), symbol.name)
    }
}

fn trace_node_text(node: Node<'_>, source: &str) -> String {
    source[node.start_byte()..node.end_byte()].to_string()
}

fn find_node_covering_range(root: Node<'_>, start: usize, end: usize) -> Option<Node<'_>> {
    let mut best = None;
    let mut cursor = root.walk();

    fn walk_covering<'a>(
        cursor: &mut tree_sitter::TreeCursor<'a>,
        start: usize,
        end: usize,
        best: &mut Option<Node<'a>>,
    ) {
        let node = cursor.node();
        if node.start_byte() <= start && node.end_byte() >= end {
            *best = Some(node);
            if cursor.goto_first_child() {
                loop {
                    walk_covering(cursor, start, end, best);
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
                cursor.goto_parent();
            }
        }
    }

    walk_covering(&mut cursor, start, end, &mut best);
    best
}

fn find_child_by_kind<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            if cursor.node().kind() == kind {
                return Some(cursor.node());
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

fn extract_callee_names(node: Node<'_>, source: &str) -> (Option<String>, Option<String>) {
    let Some(callee) = node.child_by_field_name("function") else {
        return (None, None);
    };
    let full = trace_node_text(callee, source);
    let short = if full.contains('.') {
        full.rsplit('.').next().unwrap_or(&full).to_string()
    } else {
        full.clone()
    };
    (Some(full), Some(short))
}

pub fn serialized_value<T: Serialize>(
    req_id: &str,
    operation: &str,
    value: &T,
) -> Result<serde_json::Value, Response> {
    serde_json::to_value(value)
        .map_err(|error| serialization_error_response(req_id, operation, error))
}

pub fn serialized_response<T: Serialize>(req_id: &str, operation: &str, value: &T) -> Response {
    match serialized_value(req_id, operation, value) {
        Ok(value) => Response::success(req_id, value),
        Err(response) => response,
    }
}

#[doc(hidden)]
pub fn serialized_response_with_view<T: Serialize>(
    req_id: &str,
    operation: &str,
    value: &T,
    view: Option<&crate::data_layer::checkout::CheckoutView>,
    queried_paths: &[&Path],
) -> Response {
    response_with_view(
        serialized_response(req_id, operation, value),
        view,
        queried_paths,
    )
}

#[doc(hidden)]
pub fn response_with_view(
    response: Response,
    view: Option<&crate::data_layer::checkout::CheckoutView>,
    queried_paths: &[&Path],
) -> Response {
    response_with_admitted_view(response, view, queried_paths, |_| true)
}

/// Disclose only parse gaps whose named paths the request may see.
#[doc(hidden)]
pub fn response_with_admitted_view(
    mut response: Response,
    view: Option<&crate::data_layer::checkout::CheckoutView>,
    queried_paths: &[&Path],
    admitted: impl Fn(&Path) -> bool,
) -> Response {
    if let Some(view) = view {
        let language = |path: &Path| {
            let relative = crate::callgraph_store::relative_path(view.root(), path)?;
            Some(
                view.current_state()
                    .get(relative.as_bytes())?
                    .language
                    .as_str(),
            )
        };
        let languages: BTreeSet<_> = queried_paths
            .iter()
            .filter_map(|path| language(path))
            .collect();
        if !languages.is_empty() {
            crate::data_layer::surfaces::disclose_parse_gaps(
                view,
                &[view.root().to_path_buf()],
                &mut response,
                |path| {
                    language(path).is_some_and(|label| {
                        languages.iter().any(|queried| {
                            *queried == label || coverage::family(queried).contains(&label)
                        })
                    }) && admitted(path)
                },
            );
        }
    }
    response
}

#[doc(hidden)]
pub mod coverage;

pub fn serialization_error_response(
    req_id: &str,
    operation: &str,
    error: serde_json::Error,
) -> Response {
    Response::error(
        req_id,
        "serialization_error",
        format!("{operation}: failed to serialize response: {error}"),
    )
}

#[cfg(test)]
mod outbound_serialization_failure_tests {
    use super::*;

    struct AlwaysFails;

    impl serde::Serialize for AlwaysFails {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(serde::ser::Error::custom("forced serialization failure"))
        }
    }

    #[test]
    fn serialization_failure_returns_an_error_instead_of_a_successful_null() {
        let response = serialized_response("request", "callers", &AlwaysFails);
        assert!(!response.success);
        assert_eq!(response.data["code"], "serialization_error");
        assert!(response.data["message"]
            .as_str()
            .expect("message")
            .contains("forced serialization failure"));
    }
}

pub fn store_error_response(req_id: &str, operation: &str, error: CallGraphStoreError) -> Response {
    // A published WAL generation can still be busy during writer maintenance.
    // Contention is temporary, not evidence that the persisted graph is broken.
    if error.is_transient_lock_contention() {
        return Response::error(
            req_id,
            "callgraph_building",
            format!("{operation}: persisted callgraph store is busy; retry shortly"),
        );
    }
    match error {
        CallGraphStoreError::Aft(error) if crate::data_layer::grammar::is_grammar_error(&error) => {
            crate::data_layer::grammar::error_response(req_id, &error)
        }
        CallGraphStoreError::Aft(error) => Response::error(req_id, error.code(), error.to_string()),
        CallGraphStoreError::Unavailable(message)
            if crate::view_disk_full::is_message(&message) =>
        {
            Response::error(req_id, "callgraph_unavailable", message)
        }
        CallGraphStoreError::Unavailable(message) => Response::error(
            req_id,
            "callgraph_unavailable",
            format!("{operation}: callgraph store unavailable: {message}"),
        ),
        CallGraphStoreError::StaleFiles(files) => Response::error(
            req_id,
            "callgraph_stale",
            format!(
                "{operation}: persisted callgraph store has stale files: {}",
                files.join(", ")
            ),
        ),
        other => Response::error(
            req_id,
            "callgraph_store_error",
            format!("{operation}: persisted callgraph store error: {other}"),
        ),
    }
}

/// The refusal for a target file the call graph does not cover, naming
/// whether the project's ignore rules exclude it.
pub fn not_indexed_response(
    req_id: &str,
    operation: &str,
    ctx: &dyn CallgraphQueryHost,
    path: &Path,
) -> Response {
    not_indexed_response_with_ignore(req_id, operation, path, ctx.callgraph_path_is_ignored(path))
}

/// A coverage refusal when the caller already knows whether the path is ignored.
#[doc(hidden)]
pub fn not_indexed_response_with_ignore(
    req_id: &str,
    operation: &str,
    path: &Path,
    ignored: bool,
) -> Response {
    let (reason, detail) = if ignored {
        ("ignored", "path is ignored by the project's ignore rules")
    } else {
        ("not_in_generation", "path is not part of this call graph generation (excluded, unsupported, or not yet indexed)")
    };
    Response::error_with_data(
        req_id,
        "not_indexed",
        format!(
            "{operation}: not_indexed: {detail}: {}{}",
            path.display(),
            reference_search_hint("")
        ),
        serde_json::json!({ "reason": reason, "file": path, "results": serde_json::Value::Null }),
    )
}

/// A textual fallback for places a call graph cannot cover.
pub fn reference_search_hint(suffix: &str) -> String {
    let search = aft_base::host_tool_names::offered_reply_name("aft_search");
    let tools = match (aft_base::tool_gate::reply_tool_available("grep"), search) {
        (true, Some(search)) => format!("grep or {search}"),
        (true, None) => "grep".into(),
        (false, Some(search)) => search.into(),
        (false, None) => return String::new(),
    };
    format!("; use {tools} with pattern to find references{suffix}")
}

#[cfg(test)]
mod serialization_tests {
    use super::*;

    #[test]
    fn reply_catalog_callgraph_coverage_refusal() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let reply =
                not_indexed_response_with_ignore("1", "callers", Path::new("aft_search.rs"), true);
            let search = if bare { "search" } else { "aft_search" };
            assert_eq!(reply.data["message"], format!("callers: not_indexed: path is ignored by the project's ignore rules: aft_search.rs; use grep or {search} with pattern to find references"), "{catalog}");
        });
    }

    #[test]
    fn sqlite_contention_is_retryable_but_other_store_errors_are_not() {
        for code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_LOCKED] {
            let error = CallGraphStoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("database is locked".into()),
            ));
            let response = store_error_response("request", "trace_to", error);
            assert!(!response.success);
            assert_eq!(response.data["code"], "callgraph_building");
        }
        let response = store_error_response(
            "request",
            "trace_to",
            CallGraphStoreError::Sqlite(rusqlite::Error::InvalidQuery),
        );
        assert_eq!(response.data["code"], "callgraph_store_error");
    }

    struct RefusesSerialization;

    impl Serialize for RefusesSerialization {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(serde::ser::Error::custom(
                "deliberate serialization failure",
            ))
        }
    }

    #[test]
    fn serialization_failure_is_an_error_instead_of_default_success_data() {
        let response = serialized_response("request", "call_tree", &RefusesSerialization);
        assert!(!response.success);
        assert_eq!(response.data["code"], "serialization_error");
        assert!(response.data["message"]
            .as_str()
            .is_some_and(|message| message.contains("deliberate serialization failure")));
    }
}

pub fn note_callgraph_building(ctx: &dyn CallgraphQueryHost, tool: &str) {
    ctx.note_callgraph_query(tool, 0, "building");
}

pub fn note_callgraph_served(
    ctx: &dyn CallgraphQueryHost,
    tool: &str,
    service_ms: u64,
    status: &str,
) {
    ctx.note_callgraph_query(tool, service_ms, status);
}

/// Refusal payload shared by every callgraph query whose index is not usable:
/// the analysis code plus the callgraph index status and cause, and a null
/// `results` so an unavailable graph is never read as an empty one.
fn callgraph_index_refusal(
    req_id: &str,
    code: &str,
    message: String,
    observation: IndexObservation,
) -> Response {
    Response::error_with_data(
        req_id,
        code,
        message,
        serde_json::json!({
            "index": { "callgraph": observation.consumer_json() },
            "results": serde_json::Value::Null,
        }),
    )
}

/// Refuse a callgraph query whose store is not ready. `Ready` and `Error`
/// are not refusals and must be handled by the caller; they fall back to the
/// unavailable refusal here only so the match stays total.
pub fn index_refusal_response(
    req_id: &str,
    operation: &str,
    ctx: &dyn CallgraphQueryHost,
    access: &CallgraphStoreAccess,
) -> Response {
    // Configure switches the call graph off for a home root, so the home-root
    // cause must be named before the switch: telling the user to turn the
    // index on would not help there.
    if ctx.is_home_root() {
        return home_root_disabled_response(req_id, operation);
    }
    match access {
        CallgraphStoreAccess::Off => off_response(req_id, operation),
        CallgraphStoreAccess::Building => {
            note_callgraph_building(ctx, operation);
            building_response(req_id)
        }
        CallgraphStoreAccess::Unavailable | CallgraphStoreAccess::Error(_) => {
            unavailable_for(req_id, operation, ctx)
        }
    }
}

/// The callgraph index is turned off in the resolved configuration. Nothing
/// was started; the user can enable `indexes.callgraph` to use this query.
pub fn off_response(req_id: &str, _operation: &str) -> Response {
    use aft_base::tool_gate::reply_tool_available;
    let hint = match (reply_tool_available("zoom"), reply_tool_available("grep")) {
        (true, true) => "Use zoom or grep for a local check, or ask",
        (true, false) => "Use zoom for a local check, or ask",
        (false, true) => "Use grep for a local check, or ask",
        (false, false) => "Ask",
    };
    callgraph_index_refusal(
        req_id,
        "callgraph_off",
        format!("The call-graph index is off. {hint} the person to enable call-graph indexing."),
        IndexObservation::off(),
    )
}

/// Report a build in progress without promising a time for it to finish.
pub fn building_response(req_id: &str) -> Response {
    use aft_base::tool_gate::reply_tool_available;
    let hint = match (reply_tool_available("zoom"), reply_tool_available("grep")) {
        (true, true) => {
            "; meanwhile zoom on the symbol or grep for its name, which don't give resolved callers"
        }
        (true, false) => "; meanwhile zoom on the symbol",
        (false, true) => "; meanwhile grep for its name",
        (false, false) => "",
    };
    callgraph_index_refusal(
        req_id,
        "callgraph_building",
        format!(
            "The call graph for this folder is still being built. Retry in about a minute{hint}."
        ),
        IndexObservation::building(),
    )
}

/// Return the terminal navigation response for a HOME-root callgraph store.
///
/// HOME is configured successfully, but it is not a project root and must
/// never enter the cold-build/retry loop, so the index is unavailable with the
/// `home_root` cause rather than building.
pub fn home_root_disabled_response(req_id: &str, operation: &str) -> Response {
    callgraph_index_refusal(
        req_id,
        "callgraph_unavailable",
        format!(
            "{operation}: callgraph store is disabled for home roots; open a project subdirectory to enable it"
        ),
        IndexObservation::unavailable(cause::HOME_ROOT),
    )
}

pub fn unavailable_for(req_id: &str, operation: &str, ctx: &dyn CallgraphQueryHost) -> Response {
    if let Some(reason) = ctx.cache_unavailable_reason() {
        return callgraph_index_refusal(
            req_id,
            aft_db::root_cache::CACHE_DIR_UNAVAILABLE,
            format!("{operation}: cache_dir_unavailable: {reason}"),
            IndexObservation::unavailable(aft_db::root_cache::CACHE_DIR_UNAVAILABLE),
        );
    }
    if ctx.is_home_root() {
        return home_root_disabled_response(req_id, operation);
    }
    if let Some(reason) = crate::feature_status::git_identity_unavailable_reason(ctx) {
        return callgraph_index_refusal(
            req_id,
            "callgraph_unavailable",
            format!(
                "{operation}: persisted callgraph store is unavailable in this runtime: {reason}"
            ),
            IndexObservation::unavailable(reason),
        );
    }
    if !ctx.is_worktree_bridge() && ctx.has_callgraph_project_root() {
        // A configured root whose store this runtime cannot use (for example
        // a borrowed read-only root, or a root that is being unbound): report
        // the plane's observed cause rather than "not configured".
        let observation = match crate::feature_status::observed_index_status(
            ctx,
            ctx,
            crate::feature_status::IndexPlane::Callgraph,
        ) {
            observation if observation.unavailable_reason.is_some() => observation,
            _ => IndexObservation::unavailable(cause::RUNTIME_NOT_OBSERVED),
        };
        return runtime_unavailable(req_id, operation, observation);
    }
    unavailable_response(req_id, operation, ctx.is_worktree_bridge())
}

fn runtime_unavailable(req_id: &str, operation: &str, observation: IndexObservation) -> Response {
    callgraph_index_refusal(
        req_id,
        "callgraph_unavailable",
        format!("{operation}: persisted callgraph store is unavailable in this runtime"),
        observation,
    )
}

/// Report a graph failure without disclosing details that may name unreadable paths.
#[doc(hidden)]
pub fn unavailable_without_details(req_id: &str, operation: &str) -> Response {
    runtime_unavailable(
        req_id,
        operation,
        IndexObservation::unavailable(cause::RUNTIME_NOT_OBSERVED),
    )
}

pub fn unavailable_response(req_id: &str, operation: &str, worktree: bool) -> Response {
    if worktree {
        return callgraph_index_refusal(
            req_id,
            "callgraph_unavailable",
            format!(
                "{operation}: no call graph has been built for this repository yet; it is built when the main checkout is opened{}", reference_search_hint(" in this checkout")
            ),
            IndexObservation::unavailable(cause::READ_ONLY_STORE_NOT_BUILT),
        );
    }
    Response::error(
        req_id,
        "not_configured",
        format!("{operation}: project not configured — send 'configure' first"),
    )
}

fn resolve_symbol_query(
    store: &impl CallGraphRead,
    file: &Path,
    symbol: &str,
) -> StoreAdapterResult<ResolvedStoreSymbol> {
    let nodes = store.nodes_for(file, symbol)?;
    collapse_symbol_nodes(store, file, symbol, nodes)
}

fn resolve_exact_symbol(
    store: &impl CallGraphRead,
    file: &str,
    symbol: &str,
    fallback: Option<StoreNode>,
) -> StoreAdapterResult<Option<ResolvedStoreSymbol>> {
    let nodes = store
        .nodes_for_stored(file, symbol)?
        .into_iter()
        .filter(|node| node.symbol == symbol)
        .collect::<Vec<_>>();
    if nodes.is_empty() {
        return Ok(fallback.map(|node| ResolvedStoreSymbol {
            representative: node.clone(),
            nodes: vec![node],
        }));
    }
    Ok(Some(collapse_exact_nodes(nodes)))
}

fn collapse_symbol_nodes(
    store: &impl CallGraphRead,
    file: &Path,
    query: &str,
    nodes: Vec<StoreNode>,
) -> StoreAdapterResult<ResolvedStoreSymbol> {
    let mut by_symbol: BTreeMap<String, Vec<StoreNode>> = BTreeMap::new();
    for node in nodes {
        by_symbol.entry(node.symbol.clone()).or_default().push(node);
    }

    match by_symbol.len() {
        0 => Err(CallGraphStoreError::Aft(AftError::SymbolNotFound {
            name: query.to_string(),
            file: display_file_for_error(store, file),
        })),
        1 => Ok(collapse_exact_nodes(
            by_symbol.into_values().next().unwrap_or_default(),
        )),
        _ => Err(CallGraphStoreError::Aft(AftError::AmbiguousSymbol {
            name: query.to_string(),
            candidates: by_symbol.into_keys().collect(),
        })),
    }
}

fn collapse_exact_nodes(mut nodes: Vec<StoreNode>) -> ResolvedStoreSymbol {
    nodes.sort_by(|left, right| {
        left.symbol
            .cmp(&right.symbol)
            .then(left.line.cmp(&right.line))
            .then(left.end_line.cmp(&right.end_line))
    });
    let representative = nodes[0].clone();
    ResolvedStoreSymbol {
        representative,
        nodes,
    }
}

fn prefetch_impact_callers(
    store: &impl CallGraphRead,
    file: &str,
    symbol: &str,
    max_depth: usize,
    budget: usize,
) -> StoreAdapterResult<(
    HashMap<(String, String), Vec<StoreCallSite>>,
    bool,
    usize,
    BTreeSet<(String, String)>,
)> {
    let mut callers_by_symbol = HashMap::new();
    let mut frontier = BTreeSet::from([(file.to_string(), symbol.to_string())]);
    let mut expansions = 0;
    for depth in 0..max_depth {
        let targets = frontier
            .into_iter()
            .filter(|key| !callers_by_symbol.contains_key(key))
            .collect::<Vec<_>>();
        if targets.is_empty() {
            break;
        }
        let (fetched, exhausted, examined) =
            store.direct_callers_bounded(&targets, budget.saturating_sub(expansions))?;
        expansions += examined;
        frontier = BTreeSet::new();
        if depth + 1 < max_depth && !exhausted {
            for site in fetched.values().flatten() {
                frontier.insert((site.caller.file.clone(), site.caller.symbol.clone()));
            }
        }
        callers_by_symbol.extend(fetched);
        if exhausted {
            return Ok((
                callers_by_symbol,
                true,
                expansions,
                targets.into_iter().collect(),
            ));
        }
    }
    Ok((callers_by_symbol, false, expansions, BTreeSet::new()))
}

fn prefetch_callers(
    store: &impl CallGraphRead,
    file: &str,
    symbol: &str,
    max_depth: usize,
) -> StoreAdapterResult<HashMap<(String, String), Vec<StoreCallSite>>> {
    let mut callers_by_symbol = HashMap::new();
    let mut frontier = BTreeSet::from([(file.to_string(), symbol.to_string())]);

    for depth in 0..max_depth {
        let targets = frontier
            .into_iter()
            .filter(|target| !callers_by_symbol.contains_key(target))
            .collect::<Vec<_>>();
        if targets.is_empty() {
            break;
        }
        let fetched = store.direct_callers_for_symbols(&targets)?;
        let mut next_frontier = BTreeSet::new();
        if depth + 1 < max_depth {
            for site in fetched.values().flatten() {
                next_frontier.insert((site.caller.file.clone(), site.caller.symbol.clone()));
            }
        }
        callers_by_symbol.extend(fetched);
        frontier = next_frontier;
    }

    Ok(callers_by_symbol)
}

/// Count callers omitted beyond the depth boundary once per symbol. A symbol
/// expanded through a shorter path has already contributed its callers.
/// Also returns each counted boundary symbol's own count.
fn omitted_boundary_callers(
    store: &impl CallGraphRead,
    mut boundary: BTreeSet<(String, String)>,
    expanded: &HashMap<(String, String), usize>,
) -> StoreAdapterResult<(bool, usize, HashMap<(String, String), usize>)> {
    boundary.retain(|key| !expanded.contains_key(key));
    if boundary.is_empty() {
        return Ok((false, 0, HashMap::new()));
    }
    let boundary = boundary.into_iter().collect::<Vec<_>>();
    let counts = store.direct_caller_counts_of(&boundary)?;
    let omitted = counts.values().copied().fold(0usize, usize::saturating_add);
    Ok((omitted > 0, omitted, counts))
}

#[allow(clippy::too_many_arguments)]
fn collect_callers_recursive(
    callers_by_symbol: &HashMap<(String, String), Vec<StoreCallSite>>,
    file: &str,
    symbol: &str,
    max_depth: usize,
    current_depth: usize,
    visited: &mut HashMap<(String, String), usize>,
    result: &mut Vec<StoreCallSite>,
    boundary: &mut BTreeSet<(String, String)>,
) -> StoreAdapterResult<()> {
    let key = (file.to_string(), symbol.to_string());
    if visited.get(&key).is_some_and(|best| *best <= current_depth) {
        return Ok(());
    }
    // A shallow revisit can reach callers omitted by an earlier deeper path.
    let first_visit = visited.insert(key, current_depth).is_none();

    let Some(sites) = callers_by_symbol.get(&(file.to_string(), symbol.to_string())) else {
        return Ok(());
    };
    for site in sites {
        if first_visit {
            result.push(site.clone());
        }
        if current_depth + 1 < max_depth {
            collect_callers_recursive(
                callers_by_symbol,
                &site.caller.file,
                &site.caller.symbol,
                max_depth,
                current_depth + 1,
                visited,
                result,
                boundary,
            )?;
        } else {
            boundary.insert((site.caller.file.clone(), site.caller.symbol.clone()));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn call_tree_inner(
    store: &impl CallGraphRead,
    current: &ResolvedStoreSymbol,
    max_depth: usize,
    current_depth: usize,
    visited: &mut HashSet<(String, String)>,
    memo: &mut CallTreeMemo,
    memoize_adjacency: bool,
    remaining: &mut usize,
) -> StoreAdapterResult<StoreCallTreeNode> {
    *remaining -= 1;
    let node = &current.representative;
    let visit_key = (node.file.clone(), node.symbol.clone());
    if visited.contains(&visit_key) {
        return Ok(StoreCallTreeNode {
            name: node.symbol.clone(),
            file: node.file.clone(),
            line: node.line,
            signature: node.signature.clone(),
            resolved: true,
            approximate: None,
            resolved_by: None,
            children: Vec::new(),
            depth_limited: false,
            truncated: 0,
            hidden_test_callers: 0,
            tree_list_envelope: None,
            work_gap: None,
        });
    }
    visited.insert(visit_key.clone());

    // Only adjacency rows are shared across converging paths. The visited set remains
    // path-local so repeated nodes still render independently with correct cycle guards.
    let calls = forward_calls_cached(store, current, &mut memo.adjacency, memoize_adjacency)?;
    let mut children = Vec::new();
    let mut depth_limited = false;
    let mut truncated = 0usize;

    if current_depth < max_depth {
        for call in calls.iter() {
            if *remaining == 0 {
                truncated += 1;
                break;
            }
            match call {
                ForwardCall::Resolved(site) => {
                    let resolved = resolve_call_tree_target(store, site, memo, memoize_adjacency)?;
                    if let Some(child_symbol) = resolved {
                        let mut child = call_tree_inner(
                            store,
                            &child_symbol,
                            max_depth,
                            current_depth + 1,
                            visited,
                            memo,
                            memoize_adjacency,
                            remaining,
                        )?;
                        child.approximate = edge_approximate(site);
                        child.resolved_by = edge_resolved_by(site);
                        depth_limited |= child.depth_limited;
                        truncated += child.truncated;
                        children.push(child);
                    } else {
                        *remaining -= 1;
                        children.push(StoreCallTreeNode {
                            name: site.target_symbol.clone(),
                            file: site.target_file.clone(),
                            line: site.line,
                            signature: None,
                            resolved: false,
                            approximate: edge_approximate(site),
                            resolved_by: edge_resolved_by(site),
                            children: Vec::new(),
                            depth_limited: false,
                            truncated: 0,
                            hidden_test_callers: 0,
                            tree_list_envelope: None,
                            work_gap: None,
                        });
                    }
                }
                ForwardCall::Unresolved(call) => {
                    *remaining -= 1;
                    children.push(StoreCallTreeNode {
                        name: call.symbol.clone(),
                        file: call.caller.file.clone(),
                        line: call.line,
                        signature: None,
                        resolved: false,
                        approximate: None,
                        resolved_by: None,
                        children: Vec::new(),
                        depth_limited: false,
                        truncated: 0,
                        hidden_test_callers: 0,
                        tree_list_envelope: None,
                        work_gap: None,
                    });
                }
            }
        }
    } else if !calls.is_empty() {
        depth_limited = true;
        truncated = calls.len();
    }

    visited.remove(&visit_key);
    Ok(StoreCallTreeNode {
        name: node.symbol.clone(),
        file: node.file.clone(),
        line: node.line,
        signature: node.signature.clone(),
        resolved: true,
        approximate: None,
        resolved_by: None,
        children,
        depth_limited,
        truncated,
        hidden_test_callers: 0,
        tree_list_envelope: None,
        work_gap: None,
    })
}

/// Store reads shared by the converging paths of one call-tree request. The
/// rendered tree still walks every path; only adjacency rows and edge-target
/// resolutions are fetched once.
#[derive(Default)]
struct CallTreeMemo {
    adjacency: HashMap<(String, String), Rc<[ForwardCall]>>,
    targets: HashMap<(String, String, Option<String>), Option<Rc<ResolvedStoreSymbol>>>,
}

fn resolve_call_tree_target(
    store: &impl CallGraphRead,
    site: &StoreCallSite,
    memo: &mut CallTreeMemo,
    memoize: bool,
) -> StoreAdapterResult<Option<Rc<ResolvedStoreSymbol>>> {
    // The stored target node is part of the key: resolution falls back to it
    // when the exact lookup finds nothing.
    let key = (
        site.target_file.clone(),
        site.target_symbol.clone(),
        site.target.as_ref().map(|node| node.node_id().to_string()),
    );
    if memoize {
        if let Some(resolved) = memo.targets.get(&key) {
            return Ok(resolved.clone());
        }
    }
    let resolved = resolve_exact_symbol(
        store,
        &site.target_file,
        &site.target_symbol,
        site.target.clone(),
    )?
    .map(Rc::new);
    if memoize {
        memo.targets.insert(key, resolved.clone());
    }
    Ok(resolved)
}

fn forward_calls_cached(
    store: &impl CallGraphRead,
    current: &ResolvedStoreSymbol,
    cache: &mut HashMap<(String, String), Rc<[ForwardCall]>>,
    memoize: bool,
) -> StoreAdapterResult<Rc<[ForwardCall]>> {
    let key = (
        current.representative.file.clone(),
        current.representative.symbol.clone(),
    );
    if memoize {
        if let Some(calls) = cache.get(&key) {
            return Ok(Rc::clone(calls));
        }
    }
    let calls: Rc<[ForwardCall]> = forward_calls_for_nodes(store, &current.nodes)?.into();
    if memoize {
        cache.insert(key, Rc::clone(&calls));
    }
    Ok(calls)
}

fn forward_calls_for_nodes(
    store: &impl CallGraphRead,
    nodes: &[StoreNode],
) -> StoreAdapterResult<Vec<ForwardCall>> {
    let mut calls = Vec::new();
    for node in nodes {
        calls.extend(
            store
                .outgoing_calls_of(node)?
                .into_iter()
                .map(ForwardCall::Resolved),
        );
        calls.extend(
            store
                .unresolved_calls_of(node)?
                .into_iter()
                .map(ForwardCall::Unresolved),
        );
        let (resolved, unresolved) = macro_template_calls(store, node)?;
        calls.extend(resolved.into_iter().map(ForwardCall::Resolved));
        calls.extend(unresolved.into_iter().map(ForwardCall::Unresolved));
    }
    calls.sort_by(|left, right| {
        left.byte_start()
            .cmp(&right.byte_start())
            .then(left.line().cmp(&right.line()))
    });
    let mut seen = BTreeSet::new();
    calls.retain(|call| seen.insert(call.call_site_key()));
    Ok(calls)
}

/// The calls written inside the `macro_rules!` template of `node`, when it
/// is a macro owner (`name!`), split into those matched to a symbol and those
/// left unresolved. They are matched by name only, as `callers` lists them
/// (see [`macro_via_entries`]), so each match is marked name-resolved. A name
/// that several symbols share stays unresolved, because nothing tells which
/// of them the template calls.
fn macro_template_calls(
    store: &impl CallGraphRead,
    node: &StoreNode,
) -> StoreAdapterResult<(Vec<StoreCallSite>, Vec<StoreUnresolvedCall>)> {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    if !node.symbol.ends_with('!') {
        return Ok((resolved, unresolved));
    }
    for call in store.macro_template_calls_of(node)? {
        let mut candidates = store
            .nodes_matching(&call.symbol)?
            .into_iter()
            .filter(|candidate| candidate.name == call.symbol)
            .collect::<Vec<_>>();
        candidates.sort_by(|a, b| (&a.file, &a.symbol).cmp(&(&b.file, &b.symbol)));
        candidates.dedup_by(|a, b| a.file == b.file && a.symbol == b.symbol);
        if candidates.len() != 1 {
            unresolved.push(call);
            continue;
        }
        let target = candidates.remove(0);
        resolved.push(StoreCallSite {
            kind: MACRO_BODY_CALL_REF_KIND.to_string(),
            caller_is_test: None,
            caller: node.clone(),
            target_file: target.file.clone(),
            target_symbol: target.symbol.clone(),
            target: Some(target),
            line: call.line,
            byte_start: call.byte_start,
            byte_end: call.byte_end,
            resolved: true,
            provenance: crate::callgraph_store::PROVENANCE_NAME_MATCH.to_string(),
        });
    }
    Ok((resolved, unresolved))
}

fn forward_resolved_callees(calls: Vec<StoreCallSite>) -> Vec<(StoreNode, EdgeMarker)> {
    let mut calls = dedup_call_sites(calls);
    calls.sort_by(|left, right| {
        left.byte_start
            .cmp(&right.byte_start)
            .then(left.line.cmp(&right.line))
    });

    calls
        .into_iter()
        .filter_map(|site| {
            let edge = edge_marker(&site);
            site.target.map(|target| (target, edge))
        })
        .collect()
}

/// One entry per caller, line and target.
///
/// A call is stored for every symbol around it: nested functions, and the
/// variable or class that holds them. Only one of them is its caller, while
/// different callers can share a line.
fn dedup_call_sites(sites: Vec<StoreCallSite>) -> Vec<StoreCallSite> {
    let mut calls: Vec<StoreCallSite> = Vec::new();
    let mut by_call = HashMap::new();
    for site in sites {
        let call = (call_site_key(&site), site.byte_start, site.byte_end);
        match by_call.entry(call) {
            Entry::Vacant(entry) => {
                entry.insert(calls.len());
                calls.push(site);
            }
            Entry::Occupied(entry) => {
                let kept = &mut calls[*entry.get()];
                if caller_rank(&site.caller) < caller_rank(&kept.caller) {
                    *kept = site;
                }
            }
        }
    }
    let mut seen = HashSet::new();
    calls.retain(|site| seen.insert((call_site_key(site), site.caller.symbol.clone())));
    calls
}

pub(super) fn dedup_call_site_count(sites: Vec<StoreCallSite>) -> usize {
    dedup_call_sites(sites).len()
}

fn call_site_key(site: &StoreCallSite) -> (String, u32, String, String, String) {
    (
        site.caller.file.clone(),
        site.line,
        site.target_file.clone(),
        site.target_symbol.clone(),
        site.kind.clone(),
    )
}

/// Orders the symbols around one call, its caller first: functions before the
/// variables and types that also contain the call, then the innermost, by the
/// lines they span and, for those on the same lines, by how deep their scope is.
fn caller_rank(caller: &StoreNode) -> (bool, u32, std::cmp::Reverse<usize>) {
    (
        !matches!(caller.kind.as_str(), "function" | "method"),
        caller.end_line.saturating_sub(caller.line),
        std::cmp::Reverse(caller.symbol.matches("::").count()),
    )
}

fn trace_to_symbol_hop(node: &StoreNode) -> StoreTraceToSymbolHop {
    trace_to_symbol_hop_with_edge(node, EdgeMarker::default())
}

fn trace_to_symbol_hop_with_edge(node: &StoreNode, edge: EdgeMarker) -> StoreTraceToSymbolHop {
    StoreTraceToSymbolHop {
        symbol: node.symbol.clone(),
        file: node.file.clone(),
        line: node.line,
        approximate: edge.approximate,
        resolved_by: edge.resolved_by,
    }
}

fn trace_to_symbol_matches_target(
    file: &str,
    symbol: &str,
    to_symbol: &str,
    to_file: Option<&str>,
) -> bool {
    if !(symbol == to_symbol || unqualified_name(symbol) == to_symbol) {
        return false;
    }
    match to_file {
        Some(target_file) => file == target_file,
        None => true,
    }
}

fn unqualified_name(symbol: &str) -> &str {
    symbol.rsplit("::").next().unwrap_or(symbol)
}

/// Unknown or size-capped hashes cannot establish staleness. Otherwise stored
/// line and byte positions describe only the matching indexed content.
fn content_matches_store(
    store: &impl CallGraphRead,
    file: &str,
    current: blake3::Hash,
) -> StoreAdapterResult<bool> {
    let Some(stored) = store.stored_content_hash(file)? else {
        return Ok(true);
    };
    Ok(
        stored == crate::cache_freshness::zero_hash().to_hex().as_str()
            || stored == current.to_hex().as_str()
            || data_layer_record_keys(file, current).contains(&stored),
    )
}

/// The data layer's call graph records each file's content-record key, which
/// is derived from the file's content key (the first 128 bits of the BLAKE3
/// hash of its bytes), the language it was parsed as and the extractor
/// version, so the current bytes match exactly when they derive the stored
/// key. A `.h` header's language comes from parsing its bytes, so a key is
/// derived for each language it can be parsed as: any of them matching still
/// proves the record was extracted from these bytes.
fn data_layer_record_keys(file: &str, current: blake3::Hash) -> Vec<String> {
    use crate::data_layer::content::{language_for, record_key};
    let content =
        aft_store::ids::ContentKey::from_digest(aft_store::ids::Digest128::from_hash(&current));
    let languages = if Path::new(file)
        .extension()
        .is_some_and(|extension| extension == "h")
    {
        vec!["c".to_string(), "cpp".to_string(), "objc".to_string()]
    } else if let Some(language) = crate::data_layer::grammar::downloaded_language(Path::new(file))
    {
        vec![language.to_string()]
    } else {
        language_for(file, &[]).into_iter().collect()
    };
    languages
        .iter()
        .map(|language| record_key(content, language).digest().to_string())
        .collect()
}

fn file_matches_store(
    store: &impl CallGraphRead,
    file: &str,
    path: &Path,
) -> StoreAdapterResult<bool> {
    if aft_base::cloud_files::require_local(path).is_err() {
        return Ok(true);
    }
    let Ok(mut reader) = std::fs::File::open(path) else {
        return Ok(true);
    };
    if reader
        .metadata()
        .is_ok_and(|metadata| metadata.len() > crate::cache_freshness::CONTENT_HASH_SIZE_CAP)
    {
        return Ok(true);
    }
    let mut hasher = blake3::Hasher::new();
    if std::io::copy(&mut reader, &mut hasher).is_err() {
        return Ok(true);
    }
    content_matches_store(store, file, hasher.finalize())
}

/// The requested zero-based lines of a file, trimmed. Reading stops after the
/// last requested line, so a large file is not loaded whole to show a few call
/// sites. Like a whole-file UTF-8 read, a decoding error in the lines read
/// yields None.
fn read_source_lines_at(path: &Path, wanted: &BTreeSet<usize>) -> Option<HashMap<usize, String>> {
    use std::io::BufRead;
    let last = *wanted.last()?;
    aft_base::cloud_files::require_local(path).ok()?;
    let reader = std::io::BufReader::new(aft_base::call_places::open(path).ok()?);
    let mut lines = HashMap::with_capacity(wanted.len());
    for (index, line) in reader.lines().enumerate() {
        if index > last {
            break;
        }
        let line = line.ok()?;
        if wanted.contains(&index) {
            lines.insert(index, line.trim().to_string());
        }
    }
    Some(lines)
}

fn display_file_for_error(store: &impl CallGraphRead, file: &Path) -> String {
    absolute_file(store, file).display().to_string()
}

fn relative_file(store: &impl CallGraphRead, file: &Path) -> Result<String, AftError> {
    let absolute = absolute_file(store, file);
    crate::callgraph_store::relative_path(store.project_root(), &absolute).ok_or_else(|| {
        AftError::FileNotFound {
            path: absolute.display().to_string(),
        }
    })
}

fn absolute_file(store: &impl CallGraphRead, file: &Path) -> PathBuf {
    let full_path = if file.is_relative() {
        store.project_root().join(file)
    } else {
        file.to_path_buf()
    };
    std::fs::canonicalize(&full_path).unwrap_or(full_path)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod trace_budget_fixture;

#[cfg(test)]
mod answer_fixture;
#[cfg(test)]
mod caller_identity_tests;
#[cfg(test)]
mod parameter_flow_tests;
#[cfg(test)]
mod unread_file_tests;
#[cfg(test)]
mod unresolved_call_tests;

#[cfg(test)]
pub(crate) mod trace_to_tests {
    use super::trace_budget_fixture::*;
    use super::*;

    #[cfg(windows)]
    #[test]
    fn luau_s4_relative_keys_match_plain_and_verbatim_windows_roots() {
        let dir = tempfile::tempdir().unwrap();
        let verbatim = std::fs::canonicalize(dir.path()).unwrap();
        let plain = crate::windows_path::normalize_windows_path(&verbatim);
        assert_ne!(plain, verbatim);
        std::fs::write(plain.join("source.luau"), "local answer = 42\n").unwrap();

        for root in [&plain, &verbatim] {
            let mut store = CountingStore::new();
            store.root = root.clone();
            for file in [
                PathBuf::from("source.luau"),
                plain.join("source.luau"),
                verbatim.join("source.luau"),
            ] {
                assert_eq!(relative_file(&store, &file).unwrap(), "source.luau");
            }
        }
    }

    #[test]
    fn impact_budget_bounds_boundary_work_without_inventing_roots() {
        let (store, target) = layered_store(1, 2);
        let (bounded, expansions) =
            impact_result_with_budget(&store, Path::new(&target.file), &target.symbol, 1, true, 1)
                .unwrap();
        assert_eq!(expansions, 1);
        assert_eq!(bounded.total_affected, 1);
        assert!(bounded.counts_are_lower_bounds);
        assert!(bounded.callers.iter().all(|caller| caller.root.is_none()));
        let (leaf_store, leaf_target) = layered_store(1, 1);
        let (exact, expansions) = impact_result_with_budget(
            &leaf_store,
            Path::new(&leaf_target.file),
            &leaf_target.symbol,
            5,
            true,
            1,
        )
        .unwrap();
        assert_eq!(expansions, 1);
        assert!(
            !exact.counts_are_lower_bounds,
            "exactly filling the budget is not exhaustion"
        );
    }

    #[test]
    fn impact_budget_hub_summary_and_empty_answer_are_incomplete() {
        let (store, target) = layered_store(20, 3);
        let (hub, expansions) =
            impact_result_with_budget(&store, Path::new(&target.file), &target.symbol, 5, true, 50)
                .unwrap();
        assert_eq!(expansions, 50);
        assert!(hub.hub_summary.as_ref().unwrap().counts_are_lower_bounds);
        assert_eq!(
            hub.hub_summary.as_ref().unwrap().message,
            IMPACT_BUDGET_NOTE
        );
        assert!(hub
            .sites_list_envelope
            .as_ref()
            .unwrap()
            .causes
            .contains(&crate::list_envelope::Reason::Cap));
        let (empty, expansions) =
            impact_result_with_budget(&store, Path::new(&target.file), &target.symbol, 5, true, 0)
                .unwrap();
        assert_eq!(expansions, 0);
        assert_eq!(empty.total_affected, 0);
        assert!(empty.counts_are_lower_bounds);
        assert!(!empty.incomplete.unwrap().complete);
    }

    fn converging_call_tree_store(width: usize) -> (CountingStore, StoreNode) {
        let mut store = CountingStore::new();
        let root = node("root", false);
        let helper = node("helper", false);
        let leaf = node("leaf", false);
        for fixture_node in [&root, &helper, &leaf] {
            store.add_node(fixture_node.clone());
        }
        store.add_outgoing(&helper, &leaf);

        for index in 0..width {
            let handler = node(&format!("handler_{index}"), false);
            store.add_node(handler.clone());
            store.add_outgoing(&root, &handler);
            store.add_outgoing(&handler, &helper);
        }
        (store, root)
    }

    fn call_tree_node_count(tree: &StoreCallTreeNode) -> usize {
        1 + tree
            .children
            .iter()
            .map(call_tree_node_count)
            .sum::<usize>()
    }

    #[test]
    fn call_tree_memoizes_only_adjacency_and_preserves_rendered_tree() {
        let (store, root) = converging_call_tree_store(200);

        let memoized = call_tree_result(&store, Path::new(&root.file), &root.symbol, 3, true)
            .expect("memoized call tree");
        let memoized_queries = store.total_forward_queries();

        store.reset_forward_queries();
        let resolved_root = ResolvedStoreSymbol {
            representative: root.clone(),
            nodes: vec![root],
        };
        let mut visited = HashSet::new();
        let mut unused_cache = CallTreeMemo::default();
        let mut remaining = crate::callgraph::CALL_TREE_NODE_BUDGET;
        let mut uncached = call_tree_inner(
            &store,
            &resolved_root,
            3,
            0,
            &mut visited,
            &mut unused_cache,
            false,
            &mut remaining,
        )
        .expect("uncached call tree");
        let uncached_queries = store.total_forward_queries();

        let (uncached_shown, uncached_total) = cap_items(&mut uncached.children);
        uncached.tree_list_envelope = build_callgraph_envelope(
            Unit::Items,
            uncached_shown,
            uncached_total,
            uncached.truncated,
        );

        assert_eq!(call_tree_node_count(&memoized), 46);
        assert_eq!(
            serde_json::to_vec(&memoized).expect("serialize memoized tree"),
            serde_json::to_vec(&uncached).expect("serialize uncached tree"),
            "adjacency memoization must not change rendered call-tree bytes"
        );
        assert_eq!(uncached_queries, 1_202);
        assert_eq!(memoized_queries, 406);
    }

    #[test]
    fn call_tree_resolves_each_shared_edge_target_once() {
        let (store, root) = converging_call_tree_store(200);
        let resolved_root = ResolvedStoreSymbol {
            representative: root.clone(),
            nodes: vec![root.clone()],
        };
        let lookups_for = |memoize: bool| {
            *store.node_lookups.borrow_mut() = 0;
            let mut remaining = crate::callgraph::CALL_TREE_NODE_BUDGET;
            call_tree_inner(
                &store,
                &resolved_root,
                3,
                0,
                &mut HashSet::new(),
                &mut CallTreeMemo::default(),
                memoize,
                &mut remaining,
            )
            .expect("call tree");
            *store.node_lookups.borrow()
        };
        // 200 handlers, each reached once, all calling the same helper, which
        // calls the same leaf: 200 + 200 + 200 lookups without the memo.
        assert_eq!(lookups_for(false), 600);
        // With it: each handler once, plus helper and leaf once each.
        assert_eq!(lookups_for(true), 202);
    }

    #[test]
    fn impact_does_not_show_call_text_from_a_caller_edited_since_indexing() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = CountingStore::new();
        store.root = temp.path().to_path_buf();
        let target = node("target", false);
        let mut caller = node("caller", false);
        caller.line = 2;
        store.add_node(target.clone());
        store.add_node(caller.clone());
        store.add_caller_at(&target, &caller, 2);
        let indexed = "function caller() {\n  target();\n}\n";
        std::fs::write(temp.path().join(&caller.file), indexed).unwrap();
        store.stored_hashes.insert(
            caller.file.clone(),
            crate::cache_freshness::hash_bytes(indexed.as_bytes())
                .to_hex()
                .to_string(),
        );
        let fresh =
            impact_result(&store, Path::new(&target.file), &target.symbol, 1, true).unwrap();
        assert_eq!(
            fresh.callers[0].call_expression.as_deref(),
            Some("target();")
        );
        assert_eq!(fresh.callers[0].approximate, None);
        // The unindexed edit moves the call off its stored line.
        std::fs::write(
            temp.path().join(&caller.file),
            "function caller() {\n  // moved\n  target();\n}\n",
        )
        .unwrap();
        let stale =
            impact_result(&store, Path::new(&target.file), &target.symbol, 1, true).unwrap();
        assert_eq!(stale.callers[0].call_expression, None);
        assert_eq!(stale.callers[0].approximate, Some(true));
    }

    fn trace_data_across_files_with_unindexed_edits(
        edit_source: bool,
        edit_destination: bool,
    ) -> callgraph::TraceDataResult {
        let temp = tempfile::tempdir().unwrap();
        let mut store = CountingStore::new();
        store.root = temp.path().canonicalize().unwrap();
        let source_text = "function entry(x: number) { sink(x); }\n";
        let destination_text = "function sink(p: number) { const copied = p; }\n";
        let mut source = node("entry", false);
        source.signature = Some("function entry(x: number)".into());
        let mut destination = node("sink", false);
        destination.signature = Some("function sink(p: number)".into());
        for (node, text) in [(&source, source_text), (&destination, destination_text)] {
            store.add_node(node.clone());
            std::fs::write(store.root.join(&node.file), text).unwrap();
            store.stored_hashes.insert(
                node.file.clone(),
                crate::cache_freshness::hash_bytes(text.as_bytes())
                    .to_hex()
                    .to_string(),
            );
        }
        store.add_outgoing(&source, &destination);
        let site = &mut store
            .outgoing
            .get_mut(&(source.file.clone(), source.symbol.clone()))
            .unwrap()[0];
        site.byte_start = source_text.find("sink(x)").unwrap();
        site.byte_end = site.byte_start + "sink(x)".len();
        if edit_source {
            std::fs::write(
                store.root.join(&source.file),
                format!("// source shifted\n{source_text}"),
            )
            .unwrap();
        }
        if edit_destination {
            std::fs::write(
                store.root.join(&destination.file),
                format!("// destination shifted\n{destination_text}"),
            )
            .unwrap();
        }
        trace_data_result(
            &store,
            &store.root.join(&source.file),
            "entry",
            "x",
            5,
            std::sync::Arc::new(std::sync::RwLock::new(crate::parser::SymbolCache::new())),
        )
        .unwrap()
    }

    #[test]
    fn trace_data_destination_only_edit_marks_the_first_parameter_hop_approximate() {
        let trace = trace_data_across_files_with_unindexed_edits(false, true);
        let first = trace.hops.first().expect("parameter hop into destination");
        assert_eq!(first.flow_type, "parameter");
        assert_eq!(first.file, "sink.ts");
        assert_eq!(first.variable, "p");
        assert_eq!(
            first.line, 1,
            "the hop still uses the stored parameter location"
        );
        assert!(first.approximate, "{first:?}");
        assert!(trace
            .hops
            .iter()
            .any(|hop| hop.variable == "copied" && hop.approximate));
    }

    #[test]
    fn trace_data_source_only_edit_keeps_the_first_parameter_hop_approximate() {
        let trace = trace_data_across_files_with_unindexed_edits(true, false);
        let first = trace.hops.first().expect("name-only parameter hop");
        assert_eq!(first.flow_type, "parameter");
        assert_eq!(first.file, "entry.ts");
        assert_eq!(first.variable, "x");
        assert!(first.approximate, "{first:?}");
    }

    #[test]
    fn trace_data_unchanged_files_keep_the_first_parameter_hop_exact() {
        let trace = trace_data_across_files_with_unindexed_edits(false, false);
        let first = trace.hops.first().expect("parameter hop into destination");
        assert_eq!(first.flow_type, "parameter");
        assert_eq!(first.file, "sink.ts");
        assert_eq!(first.variable, "p");
        assert!(!first.approximate, "{first:?}");
        assert!(trace
            .hops
            .iter()
            .any(|hop| hop.variable == "copied" && !hop.approximate));
    }

    #[test]
    fn impact_source_lines_stop_after_the_last_shown_line() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("caller.ts");
        let mut bytes = b"first()\n   second();  \nthird()\n".to_vec();
        // Bytes past the last shown line are never read, so an undecodable
        // tail no longer hides the call expressions above it.
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        std::fs::write(&path, bytes).unwrap();
        let lines = read_source_lines_at(&path, &BTreeSet::from([1])).unwrap();
        assert_eq!(lines, HashMap::from([(1, "second();".to_string())]));
        assert_eq!(read_source_lines_at(&path, &BTreeSet::from([3])), None);
    }

    #[test]
    fn call_tree_adjacency_hits_share_the_same_allocation() {
        let (store, root) = converging_call_tree_store(2);
        let current = ResolvedStoreSymbol {
            representative: root.clone(),
            nodes: vec![root],
        };
        let mut cache = HashMap::new();
        let first = forward_calls_cached(&store, &current, &mut cache, true).unwrap();
        let second = forward_calls_cached(&store, &current, &mut cache, true).unwrap();
        assert!(!first.is_empty());
        assert!(
            Rc::ptr_eq(&first, &second),
            "an adjacency hit must not deep-clone rows"
        );
    }

    #[test]
    fn trace_pending_endpoint_index_bounds_path_end_reads() {
        let mut store = CountingStore::new();
        let target = node("target", false);
        store.add_node(target.clone());
        let mut branch = target.clone();
        for index in 0..200 {
            let caller = node(&format!("wide_{index}"), false);
            store.add_node(caller.clone());
            store.add_caller(&target, &caller);
            branch = caller;
        }
        for index in 0..12 {
            let caller = node(&format!("deep_{index}"), index == 11);
            store.add_node(caller.clone());
            store.add_caller(&branch, &caller);
            branch = caller;
        }
        TRACE_ENDPOINT_READS.with(|count| count.set(0));
        let (result, expansions) = trace_to_result_with_budget(
            &store,
            Path::new(&target.file),
            &target.symbol,
            20,
            true,
            1_000,
        )
        .unwrap();
        // Every uncalled wide caller is a root, and so is the end of the
        // deep chain.
        assert_eq!(result.total_paths, 200);
        TRACE_ENDPOINT_READS.with(|count| {
            assert!(
                count.get() <= expansions * 2 + 1,
                "{} endpoint reads for {expansions} expansions",
                count.get()
            )
        });
    }

    #[test]
    fn reverse_frontiers_batch_caller_fetches_by_depth() {
        let (store, target) = layered_store(20, 6);

        let result = callers_result(&store, Path::new(&target.file), &target.symbol, 5, true)
            .expect("callers result");

        assert_eq!(store.total_caller_queries(), 0);
        assert_eq!(store.total_caller_frontier_queries(), 5);
        assert_eq!(store.caller_frontier_target_count(), 81);
        assert_eq!(result.total_callers, 1_620);
        assert_eq!(result.callers.len(), 15);
        assert!(result.depth_limited);
    }

    #[test]
    fn reverse_replies_batch_all_boundary_symbols_once() {
        for width in [2, 20] {
            for depth in [1, 5, 100] {
                let temp = tempfile::tempdir().unwrap();
                let (mut store, target) = layered_store(width, depth + 1);
                store.root = temp.path().to_path_buf();
                let first = store.nodes[&("layer_1_0.ts".into(), "layer_1_0".into())].clone();
                // The layered fanout supplies diamond joins; this back edge
                // makes revisiting an already expanded symbol unavoidable.
                store.add_caller(&first, &target);
                for include_tests in [false, true] {
                    for op in ["callers", "impact"] {
                        store.reset_query_counts();
                        let (depth_limited, truncated) = if op == "callers" {
                            let reply = callers_result(
                                &store,
                                Path::new(&target.file),
                                &target.symbol,
                                depth,
                                include_tests,
                            )
                            .unwrap();
                            (reply.depth_limited, reply.truncated)
                        } else {
                            // Exercise frontier batching independently of the
                            // public impact budget, including the 100-layer graph.
                            let reply = impact_result_with_budget(
                                &store,
                                Path::new(&target.file),
                                &target.symbol,
                                depth,
                                include_tests,
                                usize::MAX,
                            )
                            .unwrap();
                            (reply.0.depth_limited, reply.0.truncated)
                        };
                        assert!(depth_limited);
                        // At depth one this back edge lies beyond the boundary,
                        // so it adds one to the omitted count.
                        assert_eq!(truncated, width * width + usize::from(depth == 1));
                        assert_eq!(store.total_caller_queries(), 0);
                        assert_eq!(store.total_caller_frontier_queries(), depth);
                        assert_eq!(
                            store.caller_frontier_target_count(),
                            1 + width * (depth - 1)
                        );
                        assert_eq!(
                            store.total_caller_count_queries(),
                            1,
                            "{op}: width={width}, depth={depth}, include_tests={include_tests}"
                        );
                        assert_eq!(store.caller_count_target_count(), width);
                        let identities = store.caller_count_identities.borrow();
                        let actual: BTreeSet<_> = identities.iter().cloned().collect();
                        let expected: BTreeSet<_> = (0..width)
                            .map(|index| {
                                (
                                    format!("layer_{depth}_{index}.ts"),
                                    format!("layer_{depth}_{index}"),
                                )
                            })
                            .collect();
                        assert_eq!(
                            actual, expected,
                            "{op}: boundary identities at depth {depth}"
                        );
                        assert_eq!(
                            identities.len(),
                            actual.len(),
                            "{op}: duplicate boundary identity"
                        );
                        println!(
                            "{op}: width={width}, depth={depth}, include_tests={include_tests}: boundary_calls=1 boundary_targets={width} frontier_calls={depth} omitted={truncated}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn reverse_replies_preserve_diamond_cycle_and_hidden_test_json() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = CountingStore::new();
        store.root = temp.path().to_path_buf();
        let target = node("target", false);
        let alpha = node("alpha", false);
        let beta = node("beta", false);
        let shared = node("shared", false);
        let test = StoreNode::for_test("shared.test.ts", "test", true);
        let entry = node("entry", true);
        for item in [&target, &alpha, &beta, &shared, &test, &entry] {
            store.add_node(item.clone());
        }
        // Reverse insertion order and a duplicate exercise output sorting and
        // site deduplication independently of traversal order.
        store.add_caller_at(&target, &beta, 3);
        store.add_caller_at(&target, &alpha, 2);
        store.add_caller_at(&target, &alpha, 2);
        store.add_caller_at(&alpha, &shared, 4);
        store.add_caller_at(&beta, &shared, 4);
        store.add_caller_at(&shared, &target, 1);
        store.add_caller_at(&shared, &entry, 5);
        store.add_caller_at(&alpha, &test, 6);
        store.add_caller_at(&test, &entry, 5);

        let callers = callers_result(&store, Path::new(&target.file), &target.symbol, 2, false)
            .expect("callers result");
        assert_eq!(
            serde_json::to_string(&callers).unwrap(),
            r#"{"symbol":"target","file":"target.ts","callers":[{"file":"alpha.ts","callers":[{"symbol":"alpha","line":2}]},{"file":"beta.ts","callers":[{"symbol":"beta","line":3}]},{"file":"shared.ts","callers":[{"symbol":"shared","line":4},{"symbol":"shared","line":4}]}],"total_callers":5,"hidden_test_callers":1,"scanned_files":6,"depth_limited":true,"truncated":3,"callers_list_envelope":{"shown":4,"total":{"kind":"at_least","value":4},"unit":"items","reason":"depth","causes":["depth"],"narrow":["depth","includeTests"]}}"#
        );
        let impact = impact_result(&store, Path::new(&target.file), &target.symbol, 2, false)
            .expect("impact result");
        assert_eq!(
            serde_json::to_string(&impact).unwrap(),
            r#"{"symbol":"target","file":"target.ts","parameters":[],"total_affected":5,"hidden_test_callers":1,"affected_files":3,"callers":[{"caller_symbol":"alpha","caller_file":"alpha.ts","line":2,"parameters":[]},{"caller_symbol":"beta","caller_file":"beta.ts","line":3,"parameters":[]},{"caller_symbol":"shared","caller_file":"shared.ts","line":4,"parameters":[]},{"caller_symbol":"shared","caller_file":"shared.ts","line":4,"parameters":[]}],"depth_limited":true,"truncated":3,"sites_list_envelope":{"shown":4,"total":{"kind":"at_least","value":4},"unit":"sites","reason":"depth","causes":["depth"],"narrow":["depth","includeTests"]}}"#
        );
    }

    #[test]
    fn callers_reexpand_a_symbol_reached_later_at_a_shallower_depth() {
        let mut store = CountingStore::new();
        let target = node("target", false);
        let deep = node("deep", false);
        let middle = node("middle", false);
        let shared = node("shared", false);
        let upstream = node("upstream", false);
        let entry = node("entry", true);
        for item in [&target, &deep, &middle, &shared, &upstream, &entry] {
            store.add_node(item.clone());
        }
        store.add_caller(&target, &deep);
        store.add_caller(&deep, &middle);
        store.add_caller(&middle, &shared);
        store.add_caller(&target, &shared);
        store.add_caller(&shared, &upstream);
        store.add_caller(&upstream, &entry);
        let result =
            callers_result(&store, Path::new(&target.file), &target.symbol, 4, true).unwrap();
        assert!(result.callers.iter().any(|group| group.file == entry.file));
    }

    #[test]
    fn callers_and_impact_count_callers_omitted_at_the_depth_limit() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = CountingStore::new();
        store.root = temp.path().to_path_buf();
        let target = node("target", false);
        let boundary = node("boundary", false);
        let upstream_a = node("upstreamA", true);
        let upstream_b = node("upstreamB", true);
        for fixture_node in [&target, &boundary, &upstream_a, &upstream_b] {
            store.add_node(fixture_node.clone());
        }
        store.add_caller(&target, &boundary);
        store.add_caller(&boundary, &upstream_a);
        store.add_caller(&boundary, &upstream_b);
        let callers =
            callers_result(&store, Path::new(&target.file), &target.symbol, 1, true).unwrap();
        assert!(callers.depth_limited);
        assert_eq!(callers.truncated, 2);
        let impact =
            impact_result(&store, Path::new(&target.file), &target.symbol, 1, true).unwrap();
        assert!(impact.depth_limited);
        assert_eq!(impact.truncated, 2);
        // At depth two, upstreamA and upstreamB are both listed.
        let deeper =
            callers_result(&store, Path::new(&target.file), &target.symbol, 2, true).unwrap();
        assert!(!deeper.depth_limited);
        assert_eq!(deeper.truncated, 0);
    }

    #[test]
    fn boundary_callers_expanded_by_a_shorter_path_are_not_counted_as_omitted() {
        let mut store = CountingStore::new();
        let target = node("target", false);
        let deep = node("deep", false);
        let shared = node("shared", false);
        let entry = node("entry", true);
        for fixture_node in [&target, &deep, &shared, &entry] {
            store.add_node(fixture_node.clone());
        }
        store.add_caller(&target, &deep);
        store.add_caller(&deep, &shared);
        store.add_caller(&target, &shared);
        store.add_caller(&shared, &entry);
        let result =
            callers_result(&store, Path::new(&target.file), &target.symbol, 2, true).unwrap();
        assert!(result.callers.iter().any(|group| group.file == entry.file));
        assert!(!result.depth_limited, "every caller was listed");
        assert_eq!(result.truncated, 0);
    }

    #[test]
    // At depth one hubCaller is listed, but upstreamA and upstreamB are not.
    fn batched_boundary_counts_preserve_serialized_callers_and_impact_contract() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = CountingStore::new();
        store.root = temp.path().to_path_buf();
        let target = node("target", false);
        let boundary = node("hubCaller", false);
        let upstream_a = node("upstreamA", true);
        let upstream_b = node("upstreamB", true);
        for fixture_node in [&target, &boundary, &upstream_a, &upstream_b] {
            store.add_node(fixture_node.clone());
        }
        for line in 1..=21 {
            store.add_caller_at(&target, &boundary, line);
        }
        store.add_caller(&boundary, &upstream_a);
        store.add_caller(&boundary, &upstream_b);

        let callers = callers_result(&store, Path::new(&target.file), &target.symbol, 1, true)
            .expect("callers result");
        assert_eq!(store.total_caller_queries(), 0);
        assert_eq!(store.total_caller_frontier_queries(), 1);
        assert_eq!(store.caller_frontier_target_count(), 1);
        assert_eq!(store.total_caller_count_queries(), 1);
        assert_eq!(store.caller_count_target_count(), 1);
        assert_eq!(
            serde_json::to_string(&callers).expect("serialize callers result"),
            r#"{"symbol":"target","file":"target.ts","callers":[{"file":"hubCaller.ts","callers":[{"symbol":"hubCaller","line":1}]}],"total_callers":21,"hub_summary":{"message":"Next: 21 callers — showing 1; narrow with scope","total":21,"hidden_tests":0,"shown":1,"threshold":20,"limit":15},"scanned_files":4,"depth_limited":true,"truncated":2,"callers_list_envelope":{"shown":1,"total":{"kind":"at_least","value":1},"unit":"items","reason":"depth","causes":["depth","cap"],"narrow":["depth","includeTests"]}}"#
        );

        store.reset_query_counts();
        let impact = impact_result(&store, Path::new(&target.file), &target.symbol, 1, true)
            .expect("impact result");
        assert_eq!(store.total_caller_queries(), 0);
        // Impact's boundary scan now shares its caller-site budget.
        assert_eq!(store.total_caller_frontier_queries(), 2);
        assert_eq!(store.caller_frontier_target_count(), 2);
        assert_eq!(store.total_caller_count_queries(), 0);
        assert_eq!(
            serde_json::to_string(&impact).expect("serialize impact result"),
            r#"{"symbol":"target","file":"target.ts","parameters":[],"total_affected":21,"affected_files":1,"callers":[{"caller_symbol":"hubCaller","caller_file":"hubCaller.ts","line":1,"parameters":[]}],"hub_summary":{"message":"Next: 21 affected callers — showing 1; narrow with scope","total":21,"hidden_tests":0,"shown":1,"threshold":20,"limit":15},"depth_limited":true,"truncated":2,"sites_list_envelope":{"shown":1,"total":{"kind":"at_least","value":1},"unit":"sites","reason":"depth","causes":["depth","cap"],"narrow":["depth","includeTests"]}}"#
        );
    }

    #[test]
    fn trace_to_symbol_batches_frontiers_without_changing_shortest_path() {
        let mut store = CountingStore::new();
        let origin = node("origin", false);
        let slow = node("slow", false);
        let slow_middle = node("slowMiddle", false);
        let fast = node("fast", false);
        let target = node("target", false);
        for fixture_node in [&origin, &slow, &slow_middle, &fast, &target] {
            store.add_node(fixture_node.clone());
        }
        store.add_outgoing(&origin, &slow);
        store.add_outgoing(&origin, &fast);
        store.add_outgoing(&slow, &slow_middle);
        store.add_outgoing(&slow_middle, &target);
        store.add_outgoing(&fast, &target);

        let result = trace_to_symbol_result(
            &store,
            Path::new(&origin.file),
            &origin.symbol,
            &target.symbol,
            None,
            10,
            true,
        )
        .expect("trace-to-symbol result");
        let symbols = result
            .path
            .expect("shortest path")
            .into_iter()
            .map(|hop| hop.symbol)
            .collect::<Vec<_>>();

        assert_eq!(symbols, vec!["origin", "fast", "target"]);
        assert_eq!(store.total_frontier_queries(), 2);
        assert_eq!(store.total_forward_queries(), 0);
    }

    #[test]
    fn trace_to_symbol_ignores_hidden_test_callees_at_the_depth_limit() {
        let mut store = CountingStore::new();
        let origin = node("origin", false);
        let leaf = node("leaf", false);
        let helper = StoreNode::for_test("leaf.test.ts", "testHelper", false);
        for fixture_node in [&origin, &leaf, &helper] {
            store.add_node(fixture_node.clone());
        }
        store.add_outgoing(&origin, &leaf);
        store.add_outgoing(&leaf, &helper);

        let hidden = trace_to_symbol_result(
            &store,
            Path::new(&origin.file),
            &origin.symbol,
            "missing",
            None,
            1,
            false,
        )
        .expect("trace-to-symbol result");
        assert!(
            hidden.complete,
            "only a hidden test callee lies past the limit"
        );
        assert_eq!(hidden.reason.as_deref(), Some("no_path_found"));

        let included = trace_to_symbol_result(
            &store,
            Path::new(&origin.file),
            &origin.symbol,
            "missing",
            None,
            1,
            true,
        )
        .expect("trace-to-symbol result");
        assert!(!included.complete);
        assert_eq!(included.reason.as_deref(), Some("max_depth_exhausted"));
    }

    #[test]
    fn trace_to_caches_callers_for_convergent_path_prefixes() {
        let (store, target) = layered_store(2, 3);

        let (result, expansions) = trace_to_result_with_budget(
            &store,
            Path::new(&target.file),
            &target.symbol,
            10,
            true,
            100,
        )
        .expect("trace result");

        assert_eq!(result.total_paths, 8);
        assert!(!result.total_paths_is_lower_bound);
        assert_eq!(expansions, 15);
        // Callers are fetched in frontier batches; summed over the batches,
        // each of the 7 distinct symbols is requested exactly once.
        assert_eq!(store.total_caller_queries(), 0);
        assert_eq!(store.caller_frontier_target_count(), 7);
        assert!(
            store.total_caller_frontier_queries() < 7,
            "callers must be fetched in batches, not once per symbol: {} queries",
            store.total_caller_frontier_queries()
        );
    }

    #[test]
    fn trace_to_budget_returns_valid_paths_and_marks_counts_as_lower_bounds() {
        let (store, target) = layered_store(2, 3);

        let (result, expansions) = trace_to_result_with_budget(
            &store,
            Path::new(&target.file),
            &target.symbol,
            10,
            true,
            10,
        )
        .expect("trace result");

        assert!(result.total_paths_is_lower_bound);
        assert!(result.total_paths > 0);
        assert!(expansions <= 10);
        assert!(store.total_caller_queries() <= 10);
        let summary = result.hub_summary.expect("lower-bound summary");
        assert!(summary.counts_are_lower_bounds);
        assert!(summary.message.contains("at least"));
        for path in result.paths {
            // The fixture's outermost layer is exported and uncalled.
            assert_eq!(path.root, RootKind::PublicApi);
            assert_eq!(
                path.hops.last().map(|hop| hop.symbol.as_str()),
                Some("target")
            );
        }
    }

    #[test]
    fn trace_to_below_budget_preserves_exact_serialized_contract() {
        let mut store = CountingStore::new();
        let target = node("target", false);
        let middle = node("middle", false);
        let entry = node("entry", true);
        for fixture_node in [&target, &middle, &entry] {
            store.add_node(fixture_node.clone());
        }
        store.add_caller(&target, &middle);
        store.add_caller(&middle, &entry);

        let (result, _expansions) = trace_to_result_with_budget(
            &store,
            Path::new(&target.file),
            &target.symbol,
            10,
            true,
            100,
        )
        .expect("trace result");

        assert_eq!(
            serde_json::to_string(&result).expect("serialize trace result"),
            r#"{"target_symbol":"target","target_file":"target.ts","paths":[{"root":"public_api","hops":[{"symbol":"entry","file":"entry.ts","line":1,"exported":true},{"symbol":"middle","file":"middle.ts","line":1},{"symbol":"target","file":"target.ts","line":1}]}],"total_paths":1,"root_counts":{"public_api":1},"max_depth_reached":false,"truncated_paths":0}"#
        );
    }
}
