pub use crate::data_layer::dead_code_snapshot::{
    CallgraphExport, CallgraphOutboundCall, CallgraphSnapshot, GoInitializerGroup,
};
pub(crate) use crate::data_layer::dead_code_snapshot::{
    CALLGRAPH_PROVENANCE_REEXPORT, CALLGRAPH_PROVENANCE_TREESITTER, DISPATCHED_CALLEE_SEPARATOR,
};

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::cache_freshness::SourceStamp;
use crate::config::Config;
use crate::data_layer::read_fence::read_deny::{self, ReadDeny};
use crate::parser::{LangId, SharedSymbolCache};

pub use crate::inspect_category::{InspectCategory, InspectCategoryParseError, InspectTier};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobScope {
    project_root: PathBuf,
    roots: Vec<PathBuf>,
    scope_hash: String,
    /// What `sandbox.read_deny` keeps out of the caller's results. The
    /// project-wide analysis covers those files too, because its stored
    /// result serves callers with other settings.
    denied: Option<ReadDeny>,
    outside: Option<OutsideCheck>,
}

/// Whether the caller may read a file found outside the project. The person's
/// permission for a named folder doesn't cover every file in it.
#[derive(Clone)]
struct OutsideCheck(Arc<dyn Fn(&Path) -> bool + Send + Sync>);

impl std::fmt::Debug for OutsideCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OutsideCheck")
    }
}

impl PartialEq for OutsideCheck {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for OutsideCheck {}

impl JobScope {
    pub fn for_project(project_root: impl Into<PathBuf>) -> Self {
        let project_root = project_root.into();
        Self {
            roots: Vec::new(),
            scope_hash: "project".to_string(),
            project_root,
            denied: None,
            outside: None,
        }
    }

    /// This scope without the files outside the project that `readable`
    /// refuses. Scans that requests share by their scope list project files
    /// only, so the check doesn't take part in their key.
    pub fn with_outside_check(
        mut self,
        readable: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    ) -> Self {
        self.outside = Some(OutsideCheck(readable));
        self
    }

    /// This scope without the files that the call on this thread may not
    /// read under the sandbox or this call's read rules.
    pub fn without_denied(mut self) -> Self {
        self.denied = read_deny::current().filter(|deny| {
            std::iter::once(&self.project_root)
                .chain(&self.roots)
                .any(|root| deny.applies_below(root))
        });
        if let Some(deny) = &self.denied {
            // Requests with the same scope share a running scan by this key.
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            self.scope_hash.hash(&mut hasher);
            deny.configured().hash(&mut hasher);
            if let Some(rules) = deny.rule_filter() {
                rules.fingerprint().as_bytes().hash(&mut hasher);
            }
            self.scope_hash = format!("{:016x}", hasher.finish());
        }
        self
    }

    pub fn from_roots(project_root: impl Into<PathBuf>, roots: Vec<PathBuf>) -> Self {
        let project_root = project_root.into();
        let mut roots = roots
            .into_iter()
            .map(|root| normalize_path(&root))
            .collect::<Vec<_>>();
        roots.sort();
        roots.dedup();

        if roots.is_empty() || (roots.len() == 1 && normalize_path(&project_root) == roots[0]) {
            return Self::for_project(project_root);
        }

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for root in &roots {
            root.to_string_lossy().hash(&mut hasher);
            "\0".hash(&mut hasher);
        }

        Self {
            project_root,
            roots,
            scope_hash: format!("{:016x}", hasher.finish()),
            denied: None,
            outside: None,
        }
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn scope_hash(&self) -> &str {
        &self.scope_hash
    }

    /// Whether the project-wide result is this scope's result as it stands.
    pub fn is_project_wide(&self) -> bool {
        self.roots.is_empty() && self.denied.is_none()
    }

    /// Whether the caller named folders or files to look at.
    pub fn names_roots(&self) -> bool {
        !self.roots.is_empty()
    }

    pub fn contains(&self, path: &Path) -> bool {
        if !self.roots.is_empty() {
            let normalized = normalize_path(path);
            if !self.roots.iter().any(|root| normalized.starts_with(root)) {
                return false;
            }
        }
        !self.denies(path)
    }

    /// Whether the caller may not read `path`: `sandbox.read_deny` lists it,
    /// or it lies outside the project and is closed to the caller.
    pub fn denies(&self, path: &Path) -> bool {
        self.denied
            .as_ref()
            .is_some_and(|deny| deny.leaves_out(path))
            || self
                .outside
                .as_ref()
                .is_some_and(|check| !path.starts_with(&self.project_root) && !(check.0)(path))
    }

    /// [`Self::denies`] for a path as a stored result names it.
    pub fn denies_display_path(&self, value: &str) -> bool {
        // Joining an absolute path keeps it as it is.
        self.denied.is_some() && self.denies(&self.project_root.join(value))
    }

    pub fn contains_display_path(&self, value: &str) -> bool {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            self.contains(&path)
        } else {
            self.contains(&self.project_root.join(path))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct JobKey {
    pub category: InspectCategory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_hash: Option<String>,
}

impl JobKey {
    pub fn for_category_scope(category: InspectCategory, scope: &JobScope) -> Self {
        if category.is_tier2() {
            Self::for_project_category(category)
        } else {
            Self {
                category,
                scope_hash: Some(scope.scope_hash().to_string()),
            }
        }
    }

    pub fn for_project_category(category: InspectCategory) -> Self {
        Self {
            category,
            scope_hash: None,
        }
    }

    pub fn display_key(&self) -> String {
        match &self.scope_hash {
            Some(scope_hash) => format!("{}:{scope_hash}", self.category),
            None => self.category.to_string(),
        }
    }
}

#[derive(Clone)]
pub struct InspectSnapshot {
    pub project_root: PathBuf,
    pub approved_project_folders: Vec<PathBuf>,
    pub inspect_dir: PathBuf,
    pub config: Arc<Config>,
    pub symbol_cache: SharedSymbolCache,
    pub inspect_writer: bool,
    pub callgraph_writer: bool,
}

impl InspectSnapshot {
    pub fn new(
        project_root: PathBuf,
        inspect_dir: PathBuf,
        config: Arc<Config>,
        symbol_cache: SharedSymbolCache,
    ) -> Self {
        Self::new_with_capabilities(project_root, inspect_dir, config, symbol_cache, true, true)
    }

    pub fn new_with_capabilities(
        project_root: PathBuf,
        inspect_dir: PathBuf,
        config: Arc<Config>,
        symbol_cache: SharedSymbolCache,
        inspect_writer: bool,
        callgraph_writer: bool,
    ) -> Self {
        Self {
            project_root,
            approved_project_folders: Vec::new(),
            inspect_dir,
            config,
            symbol_cache,
            inspect_writer,
            callgraph_writer,
        }
    }

    /// Boundary for a normalized file path, or none if no project folder covers it.
    pub fn diagnostics_project_folder(&self, file: &Path) -> Option<Cow<'_, Path>> {
        crate::lsp::roots::project_folder_for_file(
            file,
            Some(&self.project_root),
            &self.approved_project_folders,
        )
    }
}

#[derive(Clone)]
pub struct WorkerCtx {
    pub project_root: PathBuf,
    pub inspect_dir: PathBuf,
    pub config: Arc<Config>,
    pub symbol_cache: SharedSymbolCache,
}

impl From<&InspectSnapshot> for WorkerCtx {
    fn from(snapshot: &InspectSnapshot) -> Self {
        Self {
            project_root: snapshot.project_root.clone(),
            inspect_dir: snapshot.inspect_dir.clone(),
            config: Arc::clone(&snapshot.config),
            symbol_cache: Arc::clone(&snapshot.symbol_cache),
        }
    }
}

#[derive(Clone)]
pub struct InspectJob {
    pub job_id: u64,
    pub key: JobKey,
    pub category: InspectCategory,
    pub scope_files: Vec<PathBuf>,
    pub project_root: PathBuf,
    pub inspect_dir: PathBuf,
    pub config: Arc<Config>,
    pub symbol_cache: SharedSymbolCache,
    pub inspect_writer: bool,
    pub callgraph_writer: bool,
    pub callgraph_snapshot: Option<Arc<CallgraphSnapshot>>,
}

impl InspectJob {
    pub fn worker_ctx(&self) -> WorkerCtx {
        WorkerCtx {
            project_root: self.project_root.clone(),
            inspect_dir: self.inspect_dir.clone(),
            config: Arc::clone(&self.config),
            symbol_cache: Arc::clone(&self.symbol_cache),
        }
    }

    /// Tier-1 jobs retain their scope hash, and `project` identifies the
    /// complete project file set rather than a user-selected subset.
    pub fn is_full_project_scope(&self) -> bool {
        self.key.scope_hash.as_deref() == Some("project")
    }
}

pub(crate) fn is_js_ts_language(language: LangId) -> bool {
    matches!(
        language,
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript
    )
}

pub(crate) fn dead_code_supports_language(language: LangId) -> bool {
    is_js_ts_language(language) || callgraph_store_dead_code_supports_language(language)
}

/// A non-JS/TS program source that one of the project checks can analyze.
/// Documentation and data files can contribute to metrics without implying
/// that the JavaScript and TypeScript graph checks missed a program source.
#[doc(hidden)]
pub fn is_non_js_ts_project_analysis_file(path: &Path) -> bool {
    use super::scanners::{complexity, duplicates};

    aft_base::lang_id::language_by_extension(path).is_some_and(|language| {
        !is_js_ts_language(language)
            && !matches!(
                language,
                LangId::Html | LangId::Markdown | LangId::Json | LangId::Yaml | LangId::Toml
            )
            && (complexity::supports_language(language)
                || duplicates::is_supported_language(language)
                || dead_code_supports_language(language))
    })
}

#[cfg(test)]
mod language_coverage_tests {
    use super::*;

    #[test]
    fn graph_coverage_counts_program_sources_not_documents_or_data() {
        for path in ["lib.rs", "main.py", "Example.java", "setup.sh"] {
            assert!(
                is_non_js_ts_project_analysis_file(Path::new(path)),
                "{path}"
            );
        }
        for path in [
            "index.tsx",
            "index.jsx",
            "README.md",
            "config.json",
            "config.yaml",
            "config.toml",
            "index.html",
            "notes.txt",
        ] {
            assert!(
                !is_non_js_ts_project_analysis_file(Path::new(path)),
                "{path}"
            );
        }
    }
}

pub(crate) fn dead_code_skipped_language(file: &Path) -> Option<&'static str> {
    let language = crate::parser::detect_language_any(file, cfg!(feature = "wasm-grammars"))?;
    (!dead_code_supports_language(language)).then(|| language_name(language))
}

/// A skipped programming language is a coverage gap, not evidence of zero
/// findings. Data and documentation files do not imply dead-code support.
#[doc(hidden)]
pub fn attach_dead_code_language_coverage(payload: &mut serde_json::Value, files: &[PathBuf]) {
    let mut supported = 0usize;
    let mut unsupported = std::collections::BTreeMap::new();
    for file in files {
        let Some(language) =
            crate::parser::detect_language_any(file, cfg!(feature = "wasm-grammars"))
        else {
            continue;
        };
        if dead_code_supports_language(language) {
            supported += 1;
        } else if !crate::calls::call_node_kinds(language).is_empty() {
            *unsupported.entry(language_name(language)).or_insert(0usize) += 1;
        }
    }
    payload["supported_language_files"] = serde_json::json!(supported);
    let mut gaps = payload["gaps"].as_array().cloned().unwrap_or_default();
    gaps.retain(|gap| gap["kind"] != "language_unsupported");
    let unsupported_only = supported == 0 && !unsupported.is_empty();
    if unsupported_only {
        if let Some(object) = payload.as_object_mut() {
            for key in [
                "unavailable",
                "callgraph_available",
                "callgraph_unavailable_reason",
                "not_computed",
            ] {
                object.remove(key);
            }
        }
        gaps.retain(|gap| {
            !matches!(
                gap["kind"].as_str(),
                Some("tier2_unavailable" | "analysis_incomplete")
            )
        });
    }
    for (language, files) in unsupported {
        gaps.push(
            serde_json::json!({"kind": "language_unsupported", "language": language, "files": files,
            "reason": format!("{language} dead-code analysis is not supported ({files} files)")}),
        );
    }
    if !gaps.is_empty() {
        payload["complete"] = serde_json::json!(false);
        payload["gaps"] = serde_json::json!(gaps);
    }
    if supported == 0 {
        payload["count"] = serde_json::Value::Null;
    }
}

fn callgraph_store_dead_code_supports_language(language: LangId) -> bool {
    // Dead-code reachability needs real call edges, not just outline symbols.
    // Keep this narrower than every language with a tree-sitter grammar: the
    // store-backed liveness path is trusted only for languages with call-edge
    // extraction that dead-code consumes, and the call_node_kinds check keeps the
    // gate tied to the extraction substrate instead of extension names alone.
    let supported_by_store_liveness = matches!(
        language,
        LangId::Rust
            | LangId::Go
            | LangId::C
            | LangId::Cpp
            | LangId::Cuda
            | LangId::Metal
            | LangId::Zig
            | LangId::CSharp
    );
    supported_by_store_liveness && !crate::calls::call_node_kinds(language).is_empty()
}

pub(crate) fn language_name(language: LangId) -> &'static str {
    match language {
        LangId::TypeScript => "typescript",
        LangId::Tsx => "tsx",
        LangId::JavaScript => "javascript",
        LangId::Python => "python",
        LangId::Rust => "rust",
        LangId::Go => "go",
        LangId::C => "c",
        LangId::Cpp => "cpp",
        LangId::Cuda => "cuda",
        LangId::Metal => "metal",
        LangId::Zig => "zig",
        LangId::CSharp => "csharp",
        LangId::Bash => "bash",
        LangId::Html => "html",
        LangId::Markdown => "markdown",
        LangId::Yaml => "yaml",
        LangId::Solidity => "solidity",
        LangId::Scss => "scss",
        LangId::Vue => "vue",
        LangId::Json => "json",
        LangId::Scala => "scala",
        LangId::Java => "java",
        LangId::Ruby => "ruby",
        LangId::Kotlin => "kotlin",
        LangId::Swift => "swift",
        LangId::Php => "php",
        LangId::Lua => "lua",
        LangId::Luau => "luau",
        LangId::SystemVerilog => "systemverilog",
        LangId::Hlsl => "hlsl",
        LangId::Perl => "perl",
        LangId::Pascal => "pascal",
        LangId::R => "r",
        LangId::Groovy => "groovy",
        LangId::ObjC => "objc",
        LangId::Toml => "toml",
        LangId::Nix => "nix",
    }
}

#[derive(Debug, Clone)]
pub struct FileContribution {
    pub category: InspectCategory,
    pub file_path: PathBuf,
    pub freshness: SourceStamp,
    pub contribution: serde_json::Value,
    pub type_ref_names: BTreeSet<String>,
}

impl FileContribution {
    pub fn new(
        category: InspectCategory,
        file_path: impl Into<PathBuf>,
        freshness: impl Into<SourceStamp>,
        contribution: serde_json::Value,
    ) -> Self {
        let type_ref_names = type_ref_names_from_contribution(&contribution);
        Self {
            category,
            file_path: file_path.into(),
            freshness: freshness.into(),
            contribution,
            type_ref_names,
        }
    }

    pub fn with_type_ref_names<I>(mut self, type_ref_names: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        self.type_ref_names = type_ref_names.into_iter().collect();
        self.contribution =
            contribution_with_type_ref_names(self.contribution, &self.type_ref_names);
        self
    }
}

pub(crate) fn type_ref_names_from_contribution(
    contribution: &serde_json::Value,
) -> BTreeSet<String> {
    contribution
        .get("type_ref_names")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn contribution_with_type_ref_names(
    mut contribution: serde_json::Value,
    type_ref_names: &BTreeSet<String>,
) -> serde_json::Value {
    if let serde_json::Value::Object(object) = &mut contribution {
        if type_ref_names.is_empty() {
            object.remove("type_ref_names");
        } else {
            object.insert(
                "type_ref_names".to_string(),
                serde_json::Value::Array(
                    type_ref_names
                        .iter()
                        .map(|name| serde_json::Value::String(name.clone()))
                        .collect(),
                ),
            );
        }
    }
    contribution
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone)]
pub struct InspectScanSuccess {
    pub scanned_files: Vec<PathBuf>,
    pub contributions: Vec<FileContribution>,
    pub aggregate: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct InspectResult {
    pub job_id: u64,
    pub key: JobKey,
    pub category: InspectCategory,
    pub project_root: PathBuf,
    pub inspect_dir: PathBuf,
    pub config: Arc<Config>,
    pub outcome: Result<InspectScanSuccess, String>,
    pub duration: Duration,
}

impl InspectResult {
    pub fn success(job: &InspectJob, success: InspectScanSuccess, duration: Duration) -> Self {
        Self {
            job_id: job.job_id,
            key: job.key.clone(),
            category: job.category,
            project_root: job.project_root.clone(),
            inspect_dir: job.inspect_dir.clone(),
            config: Arc::clone(&job.config),
            outcome: Ok(success),
            duration,
        }
    }

    pub fn failed(job: &InspectJob, message: impl Into<String>, duration: Duration) -> Self {
        Self {
            job_id: job.job_id,
            key: job.key.clone(),
            category: job.category,
            project_root: job.project_root.clone(),
            inspect_dir: job.inspect_dir.clone(),
            config: Arc::clone(&job.config),
            outcome: Err(message.into()),
            duration,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingWaitCause {
    WaiterDropped,
    ResultChannelDisconnected,
    DeadlineElapsed,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingWait {
    pub cause: PendingWaitCause,
    pub elapsed_ms: u64,
    pub budget_ms: u64,
}

impl PendingWait {
    pub fn new(cause: PendingWaitCause, elapsed: Duration, budget: Duration) -> Self {
        Self {
            cause,
            elapsed_ms: duration_millis(elapsed),
            budget_ms: duration_millis(budget),
        }
    }

    pub fn detail(&self) -> String {
        let elapsed = display_duration_millis(self.elapsed_ms);
        let budget = display_duration_millis(self.budget_ms);
        match self.cause {
            PendingWaitCause::WaiterDropped => {
                format!("waiter dropped without outcome after {elapsed}; budget {budget}")
            }
            PendingWaitCause::ResultChannelDisconnected => {
                format!("result channel disconnected after {elapsed}; budget {budget}")
            }
            PendingWaitCause::DeadlineElapsed => {
                format!("deadline elapsed after {elapsed}; budget {budget}")
            }
        }
    }
}

fn duration_millis(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn display_duration_millis(millis: u64) -> String {
    if millis >= 1_000 && millis % 1_000 == 0 {
        format!("{}s", millis / 1_000)
    } else if millis >= 1_000 {
        format!("{:.1}s", millis as f64 / 1_000.0)
    } else {
        format!("{millis}ms")
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobOutcome {
    Fresh {
        payload: serde_json::Value,
    },
    Stale {
        cached: Option<serde_json::Value>,
        in_flight: bool,
    },
    Pending {
        in_flight: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        wait: Option<PendingWait>,
    },
    Failed {
        message: String,
    },
}

impl JobOutcome {
    pub fn off() -> Self {
        Self::Fresh {
            payload: serde_json::json!({"off": true, "complete": true}),
        }
    }
    pub fn pending(in_flight: bool) -> Self {
        Self::Pending {
            in_flight,
            wait: None,
        }
    }

    pub fn pending_wait(
        in_flight: bool,
        cause: PendingWaitCause,
        elapsed: Duration,
        budget: Duration,
    ) -> Self {
        Self::Pending {
            in_flight,
            wait: Some(PendingWait::new(cause, elapsed, budget)),
        }
    }

    pub fn pending_detail(&self) -> Option<String> {
        match self {
            Self::Pending {
                wait: Some(wait), ..
            } => Some(wait.detail()),
            _ => None,
        }
    }

    pub fn payload(&self) -> Option<&serde_json::Value> {
        match self {
            JobOutcome::Fresh { payload } => Some(payload),
            JobOutcome::Stale { cached, .. } => cached.as_ref(),
            JobOutcome::Pending { .. } | JobOutcome::Failed { .. } => None,
        }
    }

    pub fn is_stale(&self) -> bool {
        matches!(self, JobOutcome::Stale { .. })
    }

    pub fn is_pending(&self) -> bool {
        matches!(self, JobOutcome::Pending { .. })
    }

    pub fn summary_status(&self) -> Option<&'static str> {
        match self {
            JobOutcome::Fresh { .. } => None,
            JobOutcome::Stale { .. } => Some("stale"),
            JobOutcome::Pending { .. } => Some("pending"),
            JobOutcome::Failed { .. } => Some("failed"),
        }
    }
}

#[doc(hidden)]
pub use crate::file_kind::is_test_support_file;

/// Whether a project-relative path belongs to a test tree: an automated-test
/// file or a test-support file (fixture, corpus, mock, snapshot). This is the
/// same pair of predicates `aft_search` uses for its `includeTests` filter.
///
/// The code-health counts (dead code, unused exports, duplicates, TODOs) are
/// meant to describe product code. Findings in these files are still computed
/// (test files keep product symbols live, and test-only usage is reported
/// separately), but they are withheld from the headline counts and reported
/// as an `excluded_test_*` tally instead, so a generated fixture with hundreds
/// of exports or TODOs cannot drown the numbers a reader actually acts on.
pub(crate) fn is_test_tree_file(relative_path: &str) -> bool {
    is_test_file(relative_path) || is_test_support_file(relative_path)
}

/// Findings withheld from a headline count because their file is a test-tree
/// file (see [`is_test_tree_file`]). Recorded so the aggregate can say what was
/// left out instead of silently dropping it.
#[derive(Debug, Default, Clone)]
pub(crate) struct ExcludedTestTally {
    findings: usize,
    files: BTreeSet<String>,
}

impl ExcludedTestTally {
    pub(crate) fn record(&mut self, file: &str) {
        self.record_many(file, 1);
    }

    /// Records one finding that spans several files (a duplicate group).
    pub(crate) fn record_in_files<'a>(&mut self, files: impl IntoIterator<Item = &'a str>) {
        self.findings += 1;
        self.files.extend(files.into_iter().map(str::to_string));
    }

    pub(crate) fn record_many(&mut self, file: &str, findings: usize) {
        if findings == 0 {
            return;
        }
        self.findings += findings;
        self.files.insert(file.to_string());
    }

    /// Writes `excluded_test_count` (withheld findings) and
    /// `excluded_test_files` (distinct files they came from) into an aggregate.
    pub(crate) fn write_into(&self, aggregate: &mut serde_json::Value) {
        aggregate["excluded_test_count"] = serde_json::json!(self.findings);
        aggregate["excluded_test_files"] = serde_json::json!(self.files.len());
    }
}

#[doc(hidden)]
pub use crate::file_kind::is_test_file;

pub(crate) use crate::path_identity::{canonicalize_normalized, normalize_path};
