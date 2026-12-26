use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use crate::callgraph;
use crate::parser::LangId;

use super::{
    Result, StoreCallSite, StoreCallersResult, StoreImpactResult, StoreNode, StoreRefSite,
    StoreUnresolvedCall, StoredEdge, TraceToSymbolCandidate,
};

/// Bound the work spent counting unresolved possible callers.
pub const UNRESOLVED_CALL_SITE_COUNT_LIMIT: usize = 1_000;

/// Whether a call written as `call` calls something named `name`: the whole
/// text, or its last path segment.
pub fn call_is_named(call: &str, name: &str) -> bool {
    call.rsplit("::").next() == Some(name)
}

pub trait CallGraphRead {
    fn project_root(&self) -> &Path;
    /// Whether auxiliary source reads also need this graph's request policy.
    fn restricts_paths(&self) -> bool {
        false
    }
    fn admits_auxiliary_path(&self, _absolute: &Path) -> bool {
        true
    }
    fn project_key(&self) -> &str;
    fn sqlite_path(&self) -> &Path;
    fn is_current(&self) -> bool;
    fn edge_snapshot(&self) -> Result<BTreeSet<StoredEdge>>;
    fn indexed_file_count(&self) -> Result<usize>;
    fn node_for(&self, file_rel: &Path, symbol: &str) -> Result<StoreNode>;
    fn nodes_for(&self, file_rel: &Path, symbol: &str) -> Result<Vec<StoreNode>>;
    /// `nodes_for` for a file path this store returned (store-relative and
    /// already resolved), without resolving it against the filesystem again.
    /// Graph walks call this once per visited node.
    fn nodes_for_stored(&self, file: &str, symbol: &str) -> Result<Vec<StoreNode>> {
        self.nodes_for(Path::new(file), symbol)
    }
    /// The indexed content hash for a path returned by this store, or `None`
    /// when unknown. Compare before pairing stored positions with live text.
    fn stored_content_hash(&self, _file: &str) -> Result<Option<String>> {
        Ok(None)
    }
    fn nodes_matching(&self, symbol: &str) -> Result<Vec<StoreNode>>;
    fn direct_callers_of(&self, file_rel: &Path, symbol: &str) -> Result<Vec<StoreCallSite>>;
    fn direct_callers_for_symbols(
        &self,
        targets: &[(String, String)],
    ) -> Result<HashMap<(String, String), Vec<StoreCallSite>>> {
        targets
            .iter()
            .cloned()
            .map(|target| {
                let callers = self.direct_callers_of(Path::new(&target.0), &target.1)?;
                Ok((target, callers))
            })
            .collect()
    }
    fn direct_caller_counts_of(
        &self,
        targets: &[(String, String)],
    ) -> Result<HashMap<(String, String), usize>>;
    /// Fetch at most `limit` caller sites, reporting whether more were found.
    /// Stop in the edge iterator, before constructing a site beyond the limit.
    fn direct_callers_bounded(
        &self,
        targets: &[(String, String)],
        limit: usize,
    ) -> Result<(HashMap<(String, String), Vec<StoreCallSite>>, bool, usize)>;
    fn outgoing_calls_for_symbols(
        &self,
        sources: &[(String, String)],
    ) -> Result<HashMap<(String, String), Vec<StoreCallSite>>>;
    fn callers_of(&self, file_rel: &Path, symbol: &str, depth: usize)
        -> Result<StoreCallersResult>;
    fn impact_of(&self, file_rel: &Path, symbol: &str, depth: usize) -> Result<StoreImpactResult>;
    fn outgoing_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreCallSite>>;
    fn resolved_self_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreCallSite>>;
    fn unresolved_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreUnresolvedCall>>;
    /// The unresolved calls named `name`, or by a path that ends in it, in the
    /// symbols `sources` names by file and scoped name. The order is
    /// unspecified. Stores that can answer for a whole file at once do.
    fn unresolved_calls_named(
        &self,
        sources: &[(String, String)],
        name: &str,
    ) -> Result<Vec<StoreUnresolvedCall>> {
        let mut calls = Vec::new();
        for (file, symbol) in sources {
            for node in self.nodes_for_stored(file, symbol)? {
                if node.symbol != *symbol {
                    continue;
                }
                calls.extend(
                    self.unresolved_calls_of(&node)?
                        .into_iter()
                        .filter(|call| call_is_named(&call.symbol, name)),
                );
            }
        }
        Ok(calls)
    }
    /// Call locations omitted by a request's read policy, without target names.
    /// A source trace must not report these calls as unresolved
    /// just because it cannot see their indexed targets.
    fn omitted_call_spans_of(&self, _node: &StoreNode) -> Result<Vec<(usize, usize)>> {
        Ok(Vec::new())
    }
    /// Raw ref rows whose short name is `short_name`, resolved or not, for
    /// each `(kind, limit)` asked: at most `limit` rows of that kind, in file
    /// and line order. `callers` uses it to find macro invocations and macro
    /// facts by name, every kind in one pass. Stores without such rows: none.
    fn ref_sites_named(
        &self,
        short_name: &str,
        kinds: &[(&str, usize)],
    ) -> Result<Vec<Vec<StoreRefSite>>> {
        let _ = short_name;
        Ok(vec![Vec::new(); kinds.len()])
    }
    /// The calls written inside the `macro_rules!` template that `node`, a
    /// macro owner (`name!`), defines, resolved or not, in source order.
    /// `call_tree` and `trace_to_symbol` follow them by name, as `callers`
    /// lists them. Stores that keep no such rows answer with none.
    fn macro_template_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreUnresolvedCall>> {
        let _ = node;
        Ok(Vec::new())
    }
    /// Unbound receiver calls of the written member name, excluding sites that
    /// already have a supplemental edge. An empty reverse graph cannot prove
    /// these calls do not reach the queried method.
    fn unresolved_method_sites_named(
        &self,
        name: &str,
        language: LangId,
    ) -> Result<Vec<StoreRefSite>> {
        let _ = (name, language);
        Ok(Vec::new())
    }
    /// Count all unresolved invocation spans with this name and return up to
    /// `limit` locations, ordered by file and source position. Unlike the
    /// general warning count, this total is exact and respects the test filter.
    fn unresolved_call_sites_named(
        &self,
        name: &str,
        language: LangId,
        include_tests: bool,
        limit: usize,
    ) -> Result<(usize, Vec<StoreRefSite>)> {
        let _ = (name, language, include_tests, limit);
        Ok((0, Vec::new()))
    }
    /// Count unresolved invocation sites, stopping at `UNRESOLVED_CALL_SITE_COUNT_LIMIT`.
    /// A count at the limit is a lower bound, not an exact total.
    fn unresolved_call_site_count(&self, language: LangId, include_tests: bool) -> Result<usize> {
        let _ = (language, include_tests);
        Ok(0)
    }
    /// Count distinct (caller file, byte start, byte end) spans with this short
    /// name, including bare imported calls. The test filter and SQL count limit
    /// match the unnamed count.
    fn unresolved_call_site_count_named(
        &self,
        name: &str,
        language: LangId,
        include_tests: bool,
    ) -> Result<usize> {
        let _ = (name, language, include_tests);
        Ok(0)
    }
    fn call_tree(
        &self,
        file_rel: &Path,
        symbol: &str,
        depth: usize,
    ) -> Result<callgraph::CallTreeNode>;
    fn trace_to(
        &self,
        file_rel: &Path,
        symbol: &str,
        max_depth: usize,
    ) -> Result<callgraph::TraceToResult>;
    fn trace_to_symbol_candidates(&self, to_symbol: &str) -> Result<Vec<TraceToSymbolCandidate>>;
    fn trace_to_symbol(
        &self,
        file_rel: &Path,
        symbol: &str,
        to_symbol: &str,
        to_file: Option<&Path>,
        max_depth: usize,
    ) -> Result<callgraph::TraceToSymbolResult>;
}

impl<T: CallGraphRead + ?Sized> CallGraphRead for Arc<T> {
    fn stored_content_hash(&self, file: &str) -> Result<Option<String>> {
        (**self).stored_content_hash(file)
    }
    fn project_root(&self) -> &Path {
        (**self).project_root()
    }
    fn project_key(&self) -> &str {
        (**self).project_key()
    }
    fn sqlite_path(&self) -> &Path {
        (**self).sqlite_path()
    }
    fn is_current(&self) -> bool {
        (**self).is_current()
    }
    fn edge_snapshot(&self) -> Result<BTreeSet<StoredEdge>> {
        (**self).edge_snapshot()
    }
    fn indexed_file_count(&self) -> Result<usize> {
        (**self).indexed_file_count()
    }
    fn node_for(&self, file_rel: &Path, symbol: &str) -> Result<StoreNode> {
        (**self).node_for(file_rel, symbol)
    }
    fn nodes_for(&self, file_rel: &Path, symbol: &str) -> Result<Vec<StoreNode>> {
        (**self).nodes_for(file_rel, symbol)
    }
    fn nodes_for_stored(&self, file: &str, symbol: &str) -> Result<Vec<StoreNode>> {
        (**self).nodes_for_stored(file, symbol)
    }
    fn nodes_matching(&self, symbol: &str) -> Result<Vec<StoreNode>> {
        (**self).nodes_matching(symbol)
    }
    fn direct_callers_of(&self, file_rel: &Path, symbol: &str) -> Result<Vec<StoreCallSite>> {
        (**self).direct_callers_of(file_rel, symbol)
    }
    fn direct_callers_for_symbols(
        &self,
        targets: &[(String, String)],
    ) -> Result<HashMap<(String, String), Vec<StoreCallSite>>> {
        (**self).direct_callers_for_symbols(targets)
    }
    fn direct_caller_counts_of(
        &self,
        targets: &[(String, String)],
    ) -> Result<HashMap<(String, String), usize>> {
        (**self).direct_caller_counts_of(targets)
    }

    fn direct_callers_bounded(
        &self,
        targets: &[(String, String)],
        limit: usize,
    ) -> Result<(HashMap<(String, String), Vec<StoreCallSite>>, bool, usize)> {
        (**self).direct_callers_bounded(targets, limit)
    }
    fn callers_of(
        &self,
        file_rel: &Path,
        symbol: &str,
        depth: usize,
    ) -> Result<StoreCallersResult> {
        (**self).callers_of(file_rel, symbol, depth)
    }
    fn impact_of(&self, file_rel: &Path, symbol: &str, depth: usize) -> Result<StoreImpactResult> {
        (**self).impact_of(file_rel, symbol, depth)
    }
    fn outgoing_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreCallSite>> {
        (**self).outgoing_calls_of(node)
    }
    fn outgoing_calls_for_symbols(
        &self,
        sources: &[(String, String)],
    ) -> Result<HashMap<(String, String), Vec<StoreCallSite>>> {
        (**self).outgoing_calls_for_symbols(sources)
    }
    fn resolved_self_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreCallSite>> {
        (**self).resolved_self_calls_of(node)
    }
    fn unresolved_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreUnresolvedCall>> {
        (**self).unresolved_calls_of(node)
    }
    fn unresolved_calls_named(
        &self,
        sources: &[(String, String)],
        name: &str,
    ) -> Result<Vec<StoreUnresolvedCall>> {
        (**self).unresolved_calls_named(sources, name)
    }
    fn ref_sites_named(
        &self,
        short_name: &str,
        kinds: &[(&str, usize)],
    ) -> Result<Vec<Vec<StoreRefSite>>> {
        (**self).ref_sites_named(short_name, kinds)
    }
    fn macro_template_calls_of(&self, node: &StoreNode) -> Result<Vec<StoreUnresolvedCall>> {
        (**self).macro_template_calls_of(node)
    }
    fn unresolved_method_sites_named(
        &self,
        name: &str,
        language: LangId,
    ) -> Result<Vec<StoreRefSite>> {
        (**self).unresolved_method_sites_named(name, language)
    }
    fn unresolved_call_site_count(&self, language: LangId, include_tests: bool) -> Result<usize> {
        (**self).unresolved_call_site_count(language, include_tests)
    }
    fn unresolved_call_sites_named(
        &self,
        name: &str,
        language: LangId,
        include_tests: bool,
        limit: usize,
    ) -> Result<(usize, Vec<StoreRefSite>)> {
        (**self).unresolved_call_sites_named(name, language, include_tests, limit)
    }
    fn unresolved_call_site_count_named(
        &self,
        name: &str,
        language: LangId,
        include_tests: bool,
    ) -> Result<usize> {
        (**self).unresolved_call_site_count_named(name, language, include_tests)
    }
    fn call_tree(
        &self,
        file_rel: &Path,
        symbol: &str,
        depth: usize,
    ) -> Result<callgraph::CallTreeNode> {
        (**self).call_tree(file_rel, symbol, depth)
    }
    fn trace_to(
        &self,
        file_rel: &Path,
        symbol: &str,
        max_depth: usize,
    ) -> Result<callgraph::TraceToResult> {
        (**self).trace_to(file_rel, symbol, max_depth)
    }
    fn trace_to_symbol_candidates(&self, to_symbol: &str) -> Result<Vec<TraceToSymbolCandidate>> {
        (**self).trace_to_symbol_candidates(to_symbol)
    }
    fn trace_to_symbol(
        &self,
        file_rel: &Path,
        symbol: &str,
        to_symbol: &str,
        to_file: Option<&Path>,
        max_depth: usize,
    ) -> Result<callgraph::TraceToSymbolResult> {
        (**self).trace_to_symbol(file_rel, symbol, to_symbol, to_file, max_depth)
    }
}
