//! Pure oxc-backed TS/JS module graph facts and export-liveness verdicts.
//!
//! H1-1 intentionally stops at an engine/API boundary: scanners wire this into
//! inspect contributions in H1-2. The engine is pure (files in, verdicts out)
//! and keeps only an in-memory facts cache keyed by file content hash + parser
//! source type + facts format. That is enough for the required warm-cache perf gate while
//! avoiding premature persistence coupling to InspectCache/AppContext.

mod facts;
mod graph;
mod resolver;
pub mod types;

use aft_base::network_share::look;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::cache_freshness::SourceStamp;
use crate::inspect::scanners::source_text::{
    graph_source_permit, read_graph_source_text, SourceText, GRAPH_TOO_LARGE,
    MAX_GRAPH_SOURCE_BYTES,
};
use oxc_span::SourceType;

use facts::parse_file_facts;
use graph::compute_verdicts;
use resolver::{normalize_path, ModuleResolver};
pub use types::{
    DecoratorFact, DynamicImportFact, ExportFact, ExportName, ExportUsage, FileFacts, FileId,
    ImportFact, ImportKind, LivenessVerdict, OxcEngineError, OxcEngineResult, OxcEngineStats,
    OxcExportVerdict, OxcFileVerdicts, OxcReExportContext, OxcResolvedEdge, ReExportFact,
    ReExportKind, ResolverConfigInput, OXC_PROVENANCE,
};

pub(crate) const FACTS_FORMAT_VERSION: u32 = 7;

pub use crate::data_layer::dead_code_snapshot::AnalyzeOptions;

#[derive(Debug, Clone, Default)]
pub struct OxcFactsCache {
    entries_by_hash: BTreeMap<String, FileFacts>,
    entries_by_path: BTreeMap<PathBuf, OxcFactsPathEntry>,
    references_by_hash: BTreeMap<String, usize>,
    payload_bytes: u64,
}

#[derive(Debug, Clone)]
struct OxcFactsPathEntry {
    mtime: SystemTime,
    size: u64,
    cache_key: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OxcFactsCacheStats {
    pub hits: usize,
    pub misses: usize,
}

impl OxcFactsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries_by_hash.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries_by_hash.is_empty()
    }

    /// Size of cached facts and their top-level collections, not the indexes
    /// around them. Maintain the subtotal on writes so a census never walks
    /// the facts cache while holding the inspect manager's lock.
    pub(crate) fn estimated_payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    fn facts_for_file(
        &mut self,
        file_id: FileId,
        path: &Path,
        metadata: &fs::Metadata,
        force_reparse: bool,
        stats: &mut OxcFactsCacheStats,
    ) -> Result<FileFacts, String> {
        let source_type = SourceType::from_path(path).unwrap_or_default();
        let source_type_key = source_type_cache_key(source_type);
        let mtime = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
        let size = metadata.len();
        let path_key = path.to_path_buf();
        let _permit = graph_source_permit(size);
        let source = match read_graph_source_text(path) {
            Ok(SourceText::Text(source)) => source,
            Ok(SourceText::TooLarge) => return Err(GRAPH_TOO_LARGE.to_string()),
            Ok(SourceText::NotUtf8) => {
                return Err("read: stream did not contain valid UTF-8".to_string())
            }
            Ok(SourceText::Vanished) => {
                return Err(format!(
                    "read: {}",
                    std::io::Error::from(std::io::ErrorKind::NotFound)
                ))
            }
            Err(error) => return Err(format!("read: {error}")),
        };

        if !force_reparse {
            if let Some(entry) = self.entries_by_path.get(&path_key) {
                if entry.mtime == mtime && entry.size == size {
                    if let Some(cached) = self.entries_by_hash.get(&entry.cache_key) {
                        // Equal metadata can hide a same-size replacement that
                        // preserves timestamps. Verify the parsed buffer too.
                        let content_hash = crate::cache_freshness::hash_bytes(source.as_bytes())
                            .to_hex()
                            .to_string();
                        if cached.content_hash == content_hash {
                            stats.hits += 1;
                            return Ok(rebind_facts(cached, file_id, path, &content_hash));
                        }
                    }
                }
            }
        }

        Ok(self.facts_for_source_with_metadata(
            file_id,
            path,
            &source,
            source_type,
            source_type_key,
            Some((mtime, size)),
            stats,
        ))
    }

    fn facts_for_source_with_metadata(
        &mut self,
        file_id: FileId,
        path: &Path,
        source: &str,
        source_type: SourceType,
        source_type_key: String,
        metadata: Option<(SystemTime, u64)>,
        stats: &mut OxcFactsCacheStats,
    ) -> FileFacts {
        let content_hash = crate::cache_freshness::hash_bytes(source.as_bytes())
            .to_hex()
            .to_string();
        // The same bytes in .js and .mjs can have different validity because
        // only .js permits the function-body script fallback.
        let script_return = facts::permits_script_return(path);
        let cache_key =
            format!("v{FACTS_FORMAT_VERSION}:{source_type_key}:{script_return}:{content_hash}");
        if let Some(cached) = self.entries_by_hash.get(&cache_key) {
            stats.hits += 1;
            let facts = rebind_facts(cached, file_id, path, &content_hash);
            if let Some((mtime, size)) = metadata {
                self.remember_path(
                    path.to_path_buf(),
                    OxcFactsPathEntry {
                        mtime,
                        size,
                        cache_key,
                    },
                );
            }
            return facts;
        }

        stats.misses += 1;
        let facts = parse_file_facts(file_id, path, source, content_hash, source_type);
        self.payload_bytes = self
            .payload_bytes
            .saturating_add(facts.estimated_payload_bytes());
        self.entries_by_hash
            .insert(cache_key.clone(), facts.clone());
        if let Some((mtime, size)) = metadata {
            self.remember_path(
                path.to_path_buf(),
                OxcFactsPathEntry {
                    mtime,
                    size,
                    cache_key,
                },
            );
        }
        facts
    }

    fn remember_path(&mut self, path: PathBuf, entry: OxcFactsPathEntry) {
        let new_key = entry.cache_key.clone();
        let previous = self.entries_by_path.insert(path, entry);
        if previous
            .as_ref()
            .is_some_and(|entry| entry.cache_key == new_key)
        {
            return;
        }
        *self.references_by_hash.entry(new_key).or_default() += 1;
        if let Some(previous) = previous {
            if let Some(count) = self.references_by_hash.get_mut(&previous.cache_key) {
                *count -= 1;
                if *count == 0 {
                    self.references_by_hash.remove(&previous.cache_key);
                    if let Some(facts) = self.entries_by_hash.remove(&previous.cache_key) {
                        self.payload_bytes = self
                            .payload_bytes
                            .saturating_sub(facts.estimated_payload_bytes());
                    }
                }
            }
        }
    }
}

fn rebind_facts(cached: &FileFacts, file_id: FileId, path: &Path, content_hash: &str) -> FileFacts {
    let mut facts = cached.clone();
    facts.file_id = file_id;
    facts.path = path.to_path_buf();
    facts.content_hash = content_hash.to_string();
    facts
}

pub(super) fn path_parse_mode(path: &Path) -> (String, bool) {
    (
        source_type_cache_key(SourceType::from_path(path).unwrap_or_default()),
        facts::permits_script_return(path),
    )
}

fn source_type_cache_key(source_type: SourceType) -> String {
    let language = if source_type.is_typescript_definition() {
        "dts"
    } else if source_type.is_typescript() {
        "ts"
    } else {
        "js"
    };
    let module_kind = if source_type.is_commonjs() {
        "commonjs"
    } else if source_type.is_module() {
        "module"
    } else if source_type.is_script() {
        "script"
    } else {
        "unambiguous"
    };
    let variant = if source_type.is_jsx() {
        "jsx"
    } else {
        "standard"
    };

    format!("{language}:{module_kind}:{variant}")
}

pub fn analyze_files(
    project_root: &Path,
    files: &[PathBuf],
    options: AnalyzeOptions,
) -> Result<OxcEngineResult, String> {
    let mut cache = OxcFactsCache::new();
    analyze_files_with_cache(project_root, files, options, &mut cache)
}

pub fn analyze_files_with_cache(
    project_root: &Path,
    files: &[PathBuf],
    options: AnalyzeOptions,
    cache: &mut OxcFactsCache,
) -> Result<OxcEngineResult, String> {
    let collected = collect_facts_with_cache(project_root, files, &options, cache);
    Ok(analyze_collected_facts(collected, options))
}

/// Per-file facts read through an [`OxcFactsCache`], before any cross-file
/// work. Holding the cache is needed only to produce these; module resolution
/// and verdicts ([`analyze_collected_facts`]) run without it.
pub(crate) struct CollectedFacts {
    project_root: PathBuf,
    facts: Vec<FileFacts>,
    cache_stats: OxcFactsCacheStats,
    errors: Vec<OxcEngineError>,
    skipped_outside_root: Vec<PathBuf>,
    stamps: BTreeMap<PathBuf, SourceStamp>,
}

pub(crate) fn collect_facts_with_cache(
    project_root: &Path,
    files: &[PathBuf],
    options: &AnalyzeOptions,
    cache: &mut OxcFactsCache,
) -> CollectedFacts {
    // De-verbatim the canonical root (Windows \\?\ form) so strip_prefix
    // against normalize_path-built module paths keeps working.
    let project_root = look::canonicalize(project_root)
        .map(|canonical| normalize_path(&canonical))
        .unwrap_or_else(|_| normalize_path(project_root));
    let force_reparse_files = normalize_option_paths(&options.force_reparse_files);
    let normalized_files = normalize_file_set(&project_root, files);
    let files = normalized_files.files;
    let skipped_outside_root = normalized_files.skipped_outside_root;
    let mut cache_stats = OxcFactsCacheStats::default();
    let mut errors = Vec::new();
    let mut facts = Vec::with_capacity(files.len());
    let mut stamps = BTreeMap::new();
    let progress = crate::tool_progress::FileProgress::current();
    let _work = aft_base::call_places::project_work(&project_root).enter();

    for (idx, path) in files.iter().enumerate() {
        if crate::inspect::scanners::source_text::graph_source_excluded(&project_root, path) {
            if let Some(progress) = &progress {
                progress.finished();
            }
            continue;
        }
        let read = look::metadata(path)
            .map_err(|error| format!("read: {error}"))
            .and_then(|metadata| {
                let read = cache.facts_for_file(
                    FileId(idx),
                    path,
                    &metadata,
                    force_reparse_files.contains(path),
                    &mut cache_stats,
                );
                let hash = read
                    .as_ref()
                    .ok()
                    .and_then(|facts| blake3::Hash::from_hex(&facts.content_hash).ok())
                    .unwrap_or_else(crate::cache_freshness::zero_hash);
                // A file that grew past the limit after its stat has no state
                // to vouch for the gap: the stat describes a small file.
                let grew = metadata.len() <= MAX_GRAPH_SOURCE_BYTES
                    && read.as_ref().is_err_and(|error| error == GRAPH_TOO_LARGE);
                let stamp = if grew {
                    SourceStamp::unproven(hash)
                } else {
                    SourceStamp::new(&metadata, hash)
                };
                stamps.insert(path.clone(), stamp);
                read
            });
        match read {
            Ok(file_facts) => facts.push(file_facts),
            Err(error) => errors.push(OxcEngineError {
                file: path.clone(),
                message: error,
            }),
        }
        if let Some(progress) = &progress {
            progress.finished();
        }
    }

    CollectedFacts {
        project_root,
        facts,
        cache_stats,
        errors,
        skipped_outside_root,
        stamps,
    }
}

pub(crate) fn analyze_collected_facts(
    collected: CollectedFacts,
    options: AnalyzeOptions,
) -> OxcEngineResult {
    OxcEngineResult {
        stamps: collected.stamps,
        ..analyze_preparsed_facts(
            collected.project_root,
            collected.facts,
            options,
            collected.cache_stats,
            collected.errors,
            collected.skipped_outside_root,
        )
    }
}

/// The collected facts without any cross-file work: no import is resolved and
/// no export is judged, so `files` and `edges` stay empty. For a scan that only
/// stores each file's facts, because the project's answer is worked out later
/// from every file's stored facts.
pub(crate) fn unanalyzed_facts(collected: CollectedFacts) -> OxcEngineResult {
    #[cfg(test)]
    run_facts_read_hook();
    let CollectedFacts {
        project_root: _,
        mut facts,
        cache_stats,
        mut errors,
        skipped_outside_root,
        stamps,
    } = collected;
    number_files_and_report_parse_errors(&mut facts, &mut errors);
    OxcEngineResult {
        files: Vec::new(),
        resolver_config_inputs: Vec::new(),
        resolver_config_fingerprint: String::new(),
        edges: Vec::new(),
        stats: OxcEngineStats {
            files: facts.len(),
            cache_hits: cache_stats.hits,
            cache_misses: cache_stats.misses,
            ..OxcEngineStats::default()
        },
        facts,
        errors,
        skipped_outside_root,
        stamps,
    }
}

/// Preserve dense FileId indexing when unreadable files were skipped or facts
/// were reconstructed from contribution records, and report the files that did
/// not parse.
fn number_files_and_report_parse_errors(facts: &mut [FileFacts], errors: &mut Vec<OxcEngineError>) {
    for (idx, fact) in facts.iter_mut().enumerate() {
        fact.file_id = FileId(idx);
        if let Some(parse_error) = &fact.parse_error {
            errors.push(OxcEngineError {
                file: fact.path.clone(),
                message: format!("parse: {parse_error}"),
            });
        }
    }
}

pub(crate) fn analyze_file_facts(
    project_root: &Path,
    facts: Vec<FileFacts>,
    options: AnalyzeOptions,
    skipped_outside_root: Vec<PathBuf>,
) -> OxcEngineResult {
    #[cfg(test)]
    ANALYZE_FILE_FACTS_CALLS.with(|calls| calls.set(calls.get() + 1));
    // Same de-verbatim rule as analyze_files_with_cache: FileFacts paths are
    // normalize_path-built, so the root they are relativized against must be too.
    let project_root = super::rollup_reads::canonicalize(project_root)
        .map(|canonical| normalize_path(&canonical))
        .unwrap_or_else(|_| normalize_path(project_root));
    analyze_preparsed_facts(
        project_root,
        facts,
        options,
        OxcFactsCacheStats::default(),
        Vec::new(),
        skipped_outside_root,
    )
}

#[cfg(test)]
thread_local! {
    /// `analyze_file_facts` calls made on this thread.
    pub(crate) static ANALYZE_FILE_FACTS_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// The number of files in each cross-file analysis made on this thread.
    pub(crate) static CROSS_FILE_ANALYSES: std::cell::RefCell<Vec<usize>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Runs once on this thread, after a scan has read its files' facts and
    /// before anything is done with them.
    pub(crate) static FACTS_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn run_facts_read_hook() {
    if let Some(hook) = FACTS_READ_HOOK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
}

fn analyze_preparsed_facts(
    project_root: PathBuf,
    mut facts: Vec<FileFacts>,
    options: AnalyzeOptions,
    cache_stats: OxcFactsCacheStats,
    mut errors: Vec<OxcEngineError>,
    skipped_outside_root: Vec<PathBuf>,
) -> OxcEngineResult {
    #[cfg(test)]
    {
        run_facts_read_hook();
        CROSS_FILE_ANALYSES.with(|analyses| analyses.borrow_mut().push(facts.len()));
    }
    number_files_and_report_parse_errors(&mut facts, &mut errors);
    let resolved_files = facts
        .iter()
        .map(|fact| fact.path.clone())
        .collect::<Vec<_>>();
    let resolver = ModuleResolver::new(&project_root, &resolved_files);
    let (resolved_modules, tracker, edges) = resolver.resolve_modules(&facts);
    let entry_points = normalize_option_paths(&options.entry_points);
    let public_api_files = normalize_option_paths(&options.public_api_files);
    let executable_root_exports =
        normalize_executable_root_exports(&options.executable_root_exports);
    let mut file_verdicts = compute_verdicts(
        &project_root,
        &resolved_modules,
        &entry_points,
        &public_api_files,
        &executable_root_exports,
        options.entry_reachability,
    );
    // An unread importer can reference any module, including through a dynamic
    // import. Missing edges cannot establish that any export is unused.
    if errors.iter().any(|error| error.message == GRAPH_TOO_LARGE) {
        mark_oversized_graph_uncertain(&mut file_verdicts);
    }
    let resolved_edges = edges
        .iter()
        .filter(|edge| edge.resolved_file.is_some())
        .count();
    let unresolved_edges = edges.len().saturating_sub(resolved_edges);
    let resolver_config_inputs = tracker.inputs();
    let resolver_config_fingerprint = tracker.fingerprint();

    OxcEngineResult {
        files: file_verdicts,
        facts,
        resolver_config_inputs,
        resolver_config_fingerprint,
        edges,
        stats: OxcEngineStats {
            files: resolved_files.len(),
            cache_hits: cache_stats.hits,
            cache_misses: cache_stats.misses,
            resolved_edges,
            unresolved_edges,
        },
        errors,
        skipped_outside_root,
        stamps: BTreeMap::new(),
    }
}

fn mark_oversized_graph_uncertain(files: &mut [OxcFileVerdicts]) {
    for file in files {
        for export in &mut file.exports {
            export.verdict = LivenessVerdict::Uncertain;
            export.reason = GRAPH_TOO_LARGE.to_string();
        }
    }
}

#[derive(Debug, Default)]
struct NormalizedFileSet {
    files: Vec<PathBuf>,
    skipped_outside_root: Vec<PathBuf>,
}

fn normalize_file_set(project_root: &Path, files: &[PathBuf]) -> NormalizedFileSet {
    let mut normalized = NormalizedFileSet::default();
    for path in files.iter().filter(|path| is_ts_js_file(path)) {
        let path = normalize_input_path(project_root, path);
        if path.strip_prefix(project_root).is_ok() {
            normalized.files.push(path);
        } else {
            normalized.skipped_outside_root.push(path);
        }
    }

    normalized.files.sort();
    normalized.files.dedup();
    normalized.skipped_outside_root.sort();
    normalized.skipped_outside_root.dedup();
    normalized
}

pub(crate) fn normalize_input_path(project_root: &Path, path: &Path) -> PathBuf {
    // Route the canonicalized form through normalize_path too: on Windows,
    // fs::canonicalize returns verbatim (\\?\C:\) paths, while every set we
    // compare module paths against (entry_points, public_api_files,
    // executable_root_exports) is built via normalize_path, which strips the
    // verbatim prefix. Returning the raw canonical form makes those membership
    // checks silently miss on Windows only.
    super::rollup_reads::canonicalize(path)
        .map(|canonical| normalize_path(&canonical))
        .unwrap_or_else(|_| {
            if path.is_absolute() {
                normalize_path(path)
            } else {
                normalize_path(&project_root.join(path))
            }
        })
}

fn normalize_executable_root_exports(
    roots: &BTreeMap<PathBuf, BTreeSet<String>>,
) -> BTreeMap<PathBuf, BTreeSet<String>> {
    let mut normalized = BTreeMap::<PathBuf, BTreeSet<String>>::new();
    for (path, exports) in roots {
        normalized
            .entry(normalize_path(path))
            .or_default()
            .extend(exports.iter().cloned());
        if let Ok(canonical) = super::rollup_reads::canonicalize(path) {
            normalized
                .entry(normalize_path(&canonical))
                .or_default()
                .extend(exports.iter().cloned());
        }
    }
    normalized
}

fn normalize_option_paths(paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    // Both insertions go through normalize_path (which de-verbatims Windows
    // \\?\ canonical forms) so membership checks against module paths built by
    // normalize_input_path always compare like with like.
    let mut normalized = BTreeSet::new();
    for path in paths {
        normalized.insert(normalize_path(path));
        if let Ok(canonical) = super::rollup_reads::canonicalize(path) {
            normalized.insert(normalize_path(&canonical));
        }
    }
    normalized
}

fn is_ts_js_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext,
                "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs"
            )
        })
}

#[cfg(test)]
mod audit_tests {
    #[test]
    fn memory_census_tracks_oxc_facts_until_last_path_is_replaced() {
        use super::*;
        let mut cache = OxcFactsCache::new();
        let mut stats = OxcFactsCacheStats::default();
        let mut cache_source = |cache: &mut OxcFactsCache, path: &str, source: &str| {
            let path = Path::new(path);
            let kind = SourceType::from_path(path).unwrap();
            cache.facts_for_source_with_metadata(
                FileId(0),
                path,
                source,
                kind,
                source_type_cache_key(kind),
                Some((std::time::UNIX_EPOCH, source.len() as u64)),
                &mut stats,
            );
        };
        assert_eq!(cache.estimated_payload_bytes(), 0);
        let with_exports = "export const first = 1; export const second = 2;";
        cache_source(&mut cache, "a.ts", with_exports);
        let first_bytes = cache.estimated_payload_bytes();
        assert!(
            first_bytes
                >= (std::mem::size_of::<FileFacts>() + 2 * std::mem::size_of::<ExportFact>())
                    as u64
        );
        cache_source(&mut cache, "b.ts", with_exports);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.estimated_payload_bytes(), first_bytes);
        cache_source(&mut cache, "a.ts", "");
        let both_bytes = cache.estimated_payload_bytes();
        assert_eq!(cache.len(), 2);
        assert!(both_bytes > first_bytes);
        cache_source(&mut cache, "b.ts", "");
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.estimated_payload_bytes(), both_bytes - first_bytes);
    }

    #[test]
    fn inspect_script_return_cache_keeps_strict_extensions_separate_when_warm() {
        use super::*;
        let root = tempfile::tempdir().unwrap();
        let paths = ["a.js", "b.mjs", "c.cjs", "d.ts"].map(|name| {
            let path = root.path().join(name);
            std::fs::write(&path, "return;\n").unwrap();
            path
        });
        let mut cache = OxcFactsCache::new();
        for warm in [false, true] {
            let result = analyze_files_with_cache(
                root.path(),
                &paths,
                AnalyzeOptions::default(),
                &mut cache,
            )
            .unwrap();
            assert_eq!(result.errors.len(), 2);
            for fact in &result.facts {
                let name = fact.path.file_name().unwrap().to_str().unwrap();
                assert_eq!(
                    fact.parse_error.is_none(),
                    matches!(name, "a.js" | "c.cjs"),
                    "{name}"
                );
            }
            if warm {
                assert_eq!(result.stats.cache_hits, 4);
            }
        }
    }
    use super::*;

    #[test]
    fn audit05_oxc_detects_preserved_metadata_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.ts");
        fs::write(&path, "export const old = 1;").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let mut cache = OxcFactsCache::new();
        let mut stats = OxcFactsCacheStats::default();
        let before = cache
            .facts_for_file(
                FileId(0),
                &path,
                &fs::metadata(&path).unwrap(),
                false,
                &mut stats,
            )
            .unwrap();
        fs::write(&path, "export const new = 1;").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let after = cache
            .facts_for_file(
                FileId(0),
                &path,
                &fs::metadata(&path).unwrap(),
                false,
                &mut stats,
            )
            .unwrap();
        assert_ne!(before.content_hash, after.content_hash);
        assert_eq!(stats.misses, 2);
    }

    #[test]
    fn audit05_oxc_reclaims_only_unreferenced_versions() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.ts");
        let b = dir.path().join("b.ts");
        fs::write(&a, "export const first = 1;").unwrap();
        fs::write(&b, "export const first = 1;").unwrap();
        let mut cache = OxcFactsCache::new();
        let mut stats = OxcFactsCacheStats::default();
        cache
            .facts_for_file(FileId(0), &a, &fs::metadata(&a).unwrap(), true, &mut stats)
            .unwrap();
        cache
            .facts_for_file(FileId(1), &b, &fs::metadata(&b).unwrap(), true, &mut stats)
            .unwrap();
        assert_eq!(cache.len(), 1);
        fs::write(&a, "export const second = 2;").unwrap();
        cache
            .facts_for_file(FileId(0), &a, &fs::metadata(&a).unwrap(), true, &mut stats)
            .unwrap();
        assert_eq!(cache.len(), 2, "b still references the first version");
        fs::write(&b, "export const second = 2;").unwrap();
        cache
            .facts_for_file(FileId(1), &b, &fs::metadata(&b).unwrap(), true, &mut stats)
            .unwrap();
        assert_eq!(cache.len(), 1, "neither path references the first version");
    }
}
