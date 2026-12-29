//! One-shot snapshot builder for configured standing index roots.
//!
//! This command deliberately owns no daemon state. It validates the complete
//! configured snapshot, acquires the same per-artifact leases used by standing
//! work, builds every selected entry/kind once, and exits. With the data layer
//! on, the kinds it builds take no lease and no breaker admission: the data
//! layer's family store orders its publications with its own writer.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use aft::callgraph;
use aft::config::{Config, IndexKind};
use aft::config_resolve::{resolve_config, ConfigWarning, ResolveResult};
use aft::semantic_index::SemanticEmbeddingModel;
use aft::standing_roots::{StandingRootEntry, StandingRoots};

/// A finite snapshot has three observable aggregate outcomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexExit {
    Success,
    Partial,
    Failure,
}

impl IndexExit {
    pub const fn code(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Partial => 2,
            Self::Failure => 1,
        }
    }
}

#[derive(Debug)]
pub struct IndexError(String);

impl IndexError {
    fn validation(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for IndexError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for IndexError {}

struct SnapshotPaths {
    current_dir: PathBuf,
    user_config_path: Option<PathBuf>,
    storage_dir: PathBuf,
}

struct SnapshotPlan {
    config: Config,
    roots: StandingRoots,
    units: Vec<SnapshotUnit>,
    notices: Vec<String>,
}

/// Builds the data layer's checkout at a root (the first path), with its
/// family store under a storage folder (the second), in the foreground.
type DataLayerBuild = fn(
    &Path,
    &Path,
    aft::data_layer::checkout::Planes,
) -> Result<aft::data_layer::surfaces::IndexOutcome, String>;

/// Fills the data layer's meaning plane (its semantic index) of the checkout
/// at a root (the first path), with the repository's store under a storage
/// folder (the second), with an embedding model's configuration, in the
/// foreground. The last argument gives the paths whose files are left out.
type DataLayerFill = fn(
    &Path,
    &Path,
    &aft::config::SemanticBackendConfig,
    aft::context::confinement::read_deny::Source,
) -> Result<aft::data_layer::surfaces::MeaningOutcome, String>;

struct SnapshotUnit {
    entry: StandingRootEntry,
    kind: IndexKind,
    writer: UnitWriter,
}

/// What builds one unit, and what fences its publication.
enum UnitWriter {
    /// The data layer, whose family store orders publications with its own
    /// writer.
    DataLayer(DataLayerBuild),
    /// The data layer's meaning plane, filled under the lock in the
    /// repository's data-layer store that one fill at a time holds.
    DataLayerFill(DataLayerFill),
}

struct UnitResult {
    usable: bool,
    gap: Option<String>,
    result_count: usize,
}

impl UnitResult {
    fn success(result_count: usize) -> Self {
        Self {
            usable: true,
            gap: None,
            result_count,
        }
    }

    fn usable_gap(result_count: usize, gap: impl Into<String>) -> Self {
        Self {
            usable: true,
            gap: Some(gap.into()),
            result_count,
        }
    }

    fn gap(gap: impl Into<String>) -> Self {
        Self {
            usable: false,
            gap: Some(gap.into()),
            result_count: 0,
        }
    }
}

/// Execute the bare `aft index` command. It has no root or index filters: the
/// configured snapshot is the complete work set.
pub fn run(args: Vec<OsString>) -> Result<IndexExit, IndexError> {
    let current_dir = std::env::current_dir().map_err(|error| {
        IndexError::validation(format!("could not determine current directory: {error}"))
    })?;
    let paths = SnapshotPaths {
        current_dir,
        user_config_path: aft::subc_config::cortexkit_user_config_path(),
        storage_dir: aft::bash_background::storage_dir(None),
    };
    run_with_paths(
        args,
        paths,
        &mut cortexkit_cli_output::Report::new(io::stdout().lock()),
    )
}

fn run_with_paths(
    args: Vec<OsString>,
    paths: SnapshotPaths,
    output: &mut impl Write,
) -> Result<IndexExit, IndexError> {
    let data_layer = aft::data_layer::surfaces::index_root as DataLayerBuild;
    run_snapshot(args, paths, data_layer, output)
}

/// Runs the snapshot using the index store's text and call-graph data and semantic index.
fn run_snapshot(
    args: Vec<OsString>,
    paths: SnapshotPaths,
    data_layer: DataLayerBuild,
    output: &mut impl Write,
) -> Result<IndexExit, IndexError> {
    parse_args(args)?;

    let ResolveResult {
        mut config,
        dropped,
        warnings,
        errors,
    } = resolve_config(&aft::subc_config::read_local_cortexkit_config_tiers(
        paths.user_config_path.as_deref(),
        &paths.current_dir,
    ));
    if !errors.is_empty() {
        return Err(IndexError::validation(format!(
            "configuration rejected: {}",
            errors.join(", ")
        )));
    }
    reject_index_refusals(&dropped, &warnings)?;
    aft::memory::profile::publish(config.memory);

    if config.index.roots.is_empty() {
        // This exact one-line response distinguishes a deliberate snapshot no-op
        // from a daemon or scheduler that will eventually discover work.
        writeln!(output, "no standing entries configured").map_err(|error| {
            IndexError::validation(format!("could not write index output: {error}"))
        })?;
        return Ok(IndexExit::Success);
    }

    config.storage_dir = Some(paths.storage_dir);
    let notices = index_notices(&warnings);
    aft::reader_floor::register_cache_hooks();
    if let Some(warning) = aft::root_cache::prepare_cache_root(&mut config) {
        return Err(IndexError::validation(format!(
            "cache_dir_unavailable: {}",
            warning.message
        )));
    }
    let plan = prepare_snapshot(config, notices, data_layer)?;

    writeln!(output, "aft index: snapshot operation").map_err(|error| {
        IndexError::validation(format!("could not write index output: {error}"))
    })?;
    for notice in &plan.notices {
        writeln!(output, "notice: {notice}").map_err(|error| {
            IndexError::validation(format!("could not write index output: {error}"))
        })?;
    }

    let mut aggregate = SnapshotAggregate::default();
    let mut data_layer_builds = DataLayerBuilds::new();
    for unit in &plan.units {
        let mut result = match &unit.writer {
            UnitWriter::DataLayer(build) => {
                build_data_layer_unit(&plan.config, unit, *build, &mut data_layer_builds)
            }
            UnitWriter::DataLayerFill(fill) => fill_data_layer_unit(&plan.config, unit, *fill),
        };

        // A full snapshot build reads every participating source file while it is
        // constructing the artifact, so this is the strict-current-state proof
        // that consumes the durable freshness flag. Partial output never clears it.
        if result.usable && result.gap.is_none() {
            if let Err(error) = plan
                .roots
                .record_strict_verification(&unit.entry.literal_path, unit.kind)
            {
                result.gap = Some(format!("could not record strict verification: {error}"));
            }
        }

        write_disclosure(output, unit, &result)?;
        aggregate.record(&result);
    }

    Ok(aggregate.exit())
}

fn parse_args(args: Vec<OsString>) -> Result<(), IndexError> {
    let Some(first) = args.into_iter().next() else {
        return Ok(());
    };
    let first = first
        .into_string()
        .map_err(|_| IndexError::validation("index arguments must be valid UTF-8"))?;
    Err(IndexError::validation(format!(
        "index is a bare snapshot operation and accepts no root or index filter flags (unexpected argument: {first})"
    )))
}

fn reject_index_refusals(
    dropped: &[aft::config_resolve::DroppedKey],
    warnings: &[ConfigWarning],
) -> Result<(), IndexError> {
    if let Some(drop) = dropped.iter().find(|drop| drop.key == "index.roots") {
        return Err(IndexError::validation(format!(
            "index.roots trust refusal from {} tier: {}",
            drop.tier, drop.reason
        )));
    }
    if let Some(warning) = warnings
        .iter()
        .find(|warning| warning.code == "invalid_index_roots")
    {
        return Err(IndexError::validation(format!(
            "index.roots validation refusal: {}",
            warning.message
        )));
    }
    Ok(())
}

fn index_notices(warnings: &[ConfigWarning]) -> Vec<String> {
    warnings
        .iter()
        .filter(|warning| warning.key == "index.roots")
        .map(|warning| warning.message.clone())
        .collect()
}

fn prepare_snapshot(
    config: Config,
    notices: Vec<String>,
    data_layer: DataLayerBuild,
) -> Result<SnapshotPlan, IndexError> {
    let roots = StandingRoots::default();
    // Resolve configured roots and pin their paths before admitting any build.
    let report = roots
        .reconcile(&config)
        .map_err(|error| IndexError::validation(error.to_string()))?;
    // One refused root (for example a symlink that now resolves elsewhere)
    // fails the whole command, so `aft index` never presents a partial
    // snapshot as complete.
    if let Some(refusal) = report.refused.first() {
        return Err(IndexError::validation(refusal.error.clone()));
    }
    if report
        .active_entries
        .iter()
        .any(|entry| entry.indexes.contains(&IndexKind::Semantic))
    {
        SemanticEmbeddingModel::from_config(&config.semantic).map_err(|error| {
            IndexError::validation(format!("semantic validation refusal: {error}"))
        })?;
    }
    for entry in &report.active_entries {
        if entry.indexes.contains(&IndexKind::Semantic) {
            collect_semantic_files(&entry.resolved_target, config.semantic.max_files)?;
        }
    }
    let mut units = Vec::new();
    for entry in report.active_entries {
        for kind in &entry.indexes {
            let writer = if *kind == IndexKind::Semantic {
                UnitWriter::DataLayerFill(aft::data_layer::surfaces::fill_root)
            } else {
                UnitWriter::DataLayer(data_layer)
            };
            units.push(SnapshotUnit {
                entry: entry.clone(),
                kind: *kind,
                writer,
            });
        }
    }
    Ok(SnapshotPlan {
        config,
        roots,
        units,
        notices,
    })
}

fn collect_semantic_files(root: &Path, max_files: usize) -> Result<Vec<PathBuf>, IndexError> {
    let mut files = callgraph::walk_project_files(
        root,
        if aft::data_layer::read_fence::active() {
            aft::project_walk::IgnoreFileAccess::Fenced
        } else {
            aft::project_walk::IgnoreFileAccess::Allowed
        },
    )
    .filter(|path| aft::semantic_index::is_semantic_indexed_extension(path))
    .collect::<Vec<_>>();
    files.sort();
    if files.len() > max_files {
        return Err(IndexError::validation(format!(
            "semantic validation refusal for {}: {} files exceeds configured maximum {}",
            root.display(),
            files.len(),
            max_files
        )));
    }
    Ok(files)
}

/// Each entry's data-layer build, by literal path: one build publishes both
/// the text and the call-graph plane, so an entry that selects both kinds
/// builds once.
type DataLayerBuilds = BTreeMap<String, Result<aft::data_layer::surfaces::IndexOutcome, String>>;

/// The search or call-graph kind of `unit`, built by the data layer with
/// `build`: the checkout's text and call-graph planes, published to the
/// repository's family store in the foreground.
fn build_data_layer_unit(
    config: &Config,
    unit: &SnapshotUnit,
    build: DataLayerBuild,
    builds: &mut DataLayerBuilds,
) -> UnitResult {
    let outcome = builds
        .entry(unit.entry.literal_path.clone())
        .or_insert_with(|| {
            let root = std::fs::canonicalize(&unit.entry.resolved_target)
                .unwrap_or_else(|_| unit.entry.resolved_target.clone());
            let storage = aft::bash_background::storage_dir(config.storage_dir.as_deref());
            build(
                &root,
                &storage,
                aft::data_layer::standing::planes(&unit.entry.indexes),
            )
        });
    match (outcome, unit.kind) {
        (Err(error), _) => UnitResult::gap(error.clone()),
        (Ok(outcome), IndexKind::Callgraph) if outcome.unparsed_files > 0 => {
            UnitResult::usable_gap(
                outcome.parsed_files,
                format!(
                    "callgraph could not parse {} file(s)",
                    outcome.unparsed_files
                ),
            )
        }
        (Ok(outcome), IndexKind::Callgraph) => UnitResult::success(outcome.parsed_files),
        (Ok(outcome), _) => UnitResult::success(outcome.files),
    }
}

/// The semantic kind of `unit`, filled by the data layer with `fill`: the
/// checkout's text plane, published if it is not current, and vectors for
/// every file meaning search applies to that no checkout of the repository
/// has embedded yet. Counts chunks, as today's semantic snapshot does.
fn fill_data_layer_unit(config: &Config, unit: &SnapshotUnit, fill: DataLayerFill) -> UnitResult {
    let root = std::fs::canonicalize(&unit.entry.resolved_target)
        .unwrap_or_else(|_| unit.entry.resolved_target.clone());
    let storage = aft::bash_background::storage_dir(config.storage_dir.as_deref());
    let denied = config.sandbox.read_deny.clone();
    let read_deny = std::sync::Arc::new(move || {
        (
            denied.clone(),
            aft::context::confinement::read_deny::home_folder(),
        )
    });
    match fill(&root, &storage, &config.semantic, read_deny) {
        Err(error) => UnitResult::gap(error),
        Ok(outcome) if outcome.files_past_cap > 0 => UnitResult::usable_gap(
            outcome.chunks,
            format!(
                "semantic left {} file(s) past semantic.max_files without vectors",
                outcome.files_past_cap
            ),
        ),
        Ok(outcome) => UnitResult::success(outcome.chunks),
    }
}

fn write_disclosure(
    output: &mut impl Write,
    unit: &SnapshotUnit,
    result: &UnitResult,
) -> Result<(), IndexError> {
    match &result.gap {
        Some(gap) => writeln!(
            output,
            "snapshot entry={:?} kind={} status=gap usable={} result_count={} reason={:?}",
            unit.entry.literal_path,
            unit.kind.as_str(),
            result.usable,
            result.result_count,
            gap
        ),
        None => writeln!(
            output,
            "snapshot entry={:?} kind={} status=success result_count={}",
            unit.entry.literal_path,
            unit.kind.as_str(),
            result.result_count
        ),
    }
    .map_err(|error| IndexError::validation(format!("could not write index output: {error}")))
}

#[derive(Default)]
struct SnapshotAggregate {
    usable: bool,
    gaps: bool,
}

impl SnapshotAggregate {
    fn record(&mut self, result: &UnitResult) {
        self.usable |= result.usable;
        self.gaps |= result.gap.is_some();
    }

    fn exit(self) -> IndexExit {
        match (self.usable, self.gaps) {
            (_, false) => IndexExit::Success,
            (true, true) => IndexExit::Partial,
            (false, true) => IndexExit::Failure,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_dir_for(storage_dir: &Path, artifact_key: &str, kind: IndexKind) -> PathBuf {
        match kind {
            IndexKind::Search => {
                aft::search_index::resolve_cache_dir_with_key(artifact_key, Some(storage_dir))
            }
            IndexKind::Semantic => storage_dir.join("semantic").join(artifact_key),
            IndexKind::Callgraph => storage_dir.join("callgraph").join(artifact_key),
        }
    }
    use aft::data_layer::surfaces::IndexOutcome;
    use aft::db::standing_roots::needs_strict_verify;
    use aft::scoped_key::resolve_standing_root;
    use tempfile::tempdir;

    fn paths(root: &Path, user_config: &Path, storage: &Path) -> SnapshotPaths {
        SnapshotPaths {
            current_dir: root.to_path_buf(),
            user_config_path: Some(user_config.to_path_buf()),
            storage_dir: storage.to_path_buf(),
        }
    }

    fn write_user_config(path: &Path, source: &str) {
        std::fs::write(path, source).unwrap();
    }

    #[test]
    fn bare_empty_snapshot_is_an_explicit_successful_noop() {
        let fixture = tempdir().unwrap();
        let user = fixture.path().join("user-aft.jsonc");
        write_user_config(&user, "{}");
        let mut output = Vec::new();

        let exit = run_with_paths(
            Vec::new(),
            paths(fixture.path(), &user, &fixture.path().join("storage")),
            &mut output,
        )
        .unwrap();

        assert_eq!(exit, IndexExit::Success);
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "no standing entries configured\n"
        );
    }

    #[test]
    fn root_and_index_filters_are_refused_before_snapshot_planning() {
        let error = parse_args(vec![OsString::from("--root")]).unwrap_err();
        assert!(error.to_string().contains("no root or index filter flags"));
        let error = parse_args(vec![OsString::from("--only=search")]).unwrap_err();
        assert!(error.to_string().contains("no root or index filter flags"));
    }

    #[test]
    fn validation_and_project_tier_trust_refusals_admit_no_builds() {
        let fixture = tempdir().unwrap();
        let storage = fixture.path().join("storage");
        let user = fixture.path().join("user-aft.jsonc");
        write_user_config(
            &user,
            r#"{ "index": { "roots": [{ "path": "relative", "indexes": ["search"] }] } }"#,
        );
        let error = run_with_paths(
            Vec::new(),
            paths(fixture.path(), &user, &storage),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("validation refusal"));
        assert!(
            !storage.join("index").exists(),
            "a validation refusal must happen before any artifact admission"
        );

        let source = fixture.path().join("source");
        std::fs::create_dir(&source).unwrap();
        write_user_config(
            &user,
            &format!(
                r#"{{ "index": {{ "roots": [{{ "path": {:?}, "indexes": ["search"] }}] }} }}"#,
                source
            ),
        );
        std::fs::create_dir(fixture.path().join(".cortexkit")).unwrap();
        std::fs::write(
            fixture.path().join(".cortexkit/aft.jsonc"),
            format!(
                r#"{{ "index": {{ "roots": [{{ "path": {:?}, "indexes": ["search"] }}] }} }}"#,
                fixture.path()
            ),
        )
        .unwrap();
        let error = run_with_paths(
            Vec::new(),
            paths(fixture.path(), &user, &storage),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("trust refusal"));
        assert!(
            !storage.join("index").exists(),
            "a trust refusal must happen before any artifact admission"
        );
    }

    #[test]
    fn search_snapshot_discloses_zero_results_and_clears_shared_strict_state() {
        let fixture = tempdir().unwrap();
        let source = fixture.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let storage = fixture.path().join("storage");
        let user = fixture.path().join("user-aft.jsonc");
        write_user_config(
            &user,
            &format!(
                r#"{{ "index": {{ "roots": [{{ "path": {:?}, "indexes": ["search"] }}] }} }}"#,
                source
            ),
        );
        let mut output = Vec::new();

        let exit = run_with_paths(
            Vec::new(),
            paths(fixture.path(), &user, &storage),
            &mut output,
        )
        .unwrap();

        assert_eq!(exit, IndexExit::Success);
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("aft index: snapshot operation"));
        assert!(output.contains("kind=search status=success result_count=0"));

        let literal_path = source.to_string_lossy().into_owned();
        let identity = resolve_standing_root(&literal_path).unwrap();
        // The empty root's snapshot is the data layer's store, not today's
        // search cache.
        assert!(storage.join("data").is_dir());
        assert!(!cache_dir_for(&storage, &identity.artifact_key, IndexKind::Search).exists());
        let conn = aft::db::open(&storage.join("aft.db")).unwrap();
        assert_eq!(
            needs_strict_verify(&conn, &literal_path, IndexKind::Search).unwrap(),
            Some(false),
            "the CLI and standing actor use the same durable freshness row"
        );
    }

    #[test]
    fn aggregate_exit_states_preserve_usable_partial_output() {
        let mut complete = SnapshotAggregate::default();
        complete.record(&UnitResult::success(0));
        assert_eq!(complete.exit(), IndexExit::Success);

        let mut partial = SnapshotAggregate::default();
        partial.record(&UnitResult::success(1));
        partial.record(&UnitResult::gap("missing"));
        assert_eq!(partial.exit(), IndexExit::Partial);

        let mut failed = SnapshotAggregate::default();
        failed.record(&UnitResult::gap("missing"));
        assert_eq!(failed.exit(), IndexExit::Failure);
    }

    /// A small Rust crate configured as one standing entry with `indexes`;
    /// returns its literal path in the configuration.
    fn standing_crate(fixture: &Path, user: &Path, indexes: &str) -> String {
        let source = fixture.join("source");
        for (path, text) in [
            ("Cargo.toml", "[package]\nname = \"demo\"\n"),
            (
                "src/lib.rs",
                "mod util;\npub fn caller() { util::callee(); }\n",
            ),
            ("src/util.rs", "pub fn callee() {}\n"),
        ] {
            let path = source.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        write_user_config(
            user,
            &format!(
                r#"{{ "index": {{ "roots": [{{ "path": {source:?}, "indexes": {indexes} }}] }} }}"#
            ),
        );
        source.to_string_lossy().into_owned()
    }

    fn strict(storage: &Path, literal_path: &str, kind: IndexKind) -> Option<bool> {
        let conn = aft::db::open(&storage.join("aft.db")).unwrap();
        needs_strict_verify(&conn, literal_path, kind).unwrap()
    }

    #[test]
    fn data_layer_snapshot_takes_no_lease_or_breaker_and_clears_strict_state() {
        let fixture = tempdir().unwrap();
        let storage = fixture.path().join("storage");
        let user = fixture.path().join("user-aft.jsonc");
        let literal_path = standing_crate(fixture.path(), &user, r#"["search", "callgraph"]"#);
        let mut output = Vec::new();

        let exit = run_snapshot(
            Vec::new(),
            paths(fixture.path(), &user, &storage),
            aft::data_layer::surfaces::index_root,
            &mut output,
        )
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert_eq!(exit, IndexExit::Success, "{output}");
        assert!(output.starts_with("aft index: snapshot operation\n"));
        assert!(
            output.contains("kind=search status=success result_count=3"),
            "{output}"
        );
        assert!(
            output.contains("kind=callgraph status=success result_count=2"),
            "{output}"
        );
        assert!(storage.join("data").is_dir());
        // Today's cache folders hold the search cache, the call-graph store,
        // their writer leases and the build breaker: none is created.
        let identity = resolve_standing_root(&literal_path).unwrap();
        for kind in [IndexKind::Search, IndexKind::Callgraph] {
            let dir = cache_dir_for(&storage, &identity.artifact_key, kind);
            assert!(!dir.exists(), "{}", dir.display());
            assert_eq!(strict(&storage, &literal_path, kind), Some(false));
        }
    }

    #[test]
    fn data_layer_snapshot_with_an_unparsed_file_is_partial_and_keeps_its_strict_state() {
        fn one_unparsed(
            _root: &Path,
            _storage: &Path,
            _planes: aft::data_layer::checkout::Planes,
        ) -> Result<IndexOutcome, String> {
            Ok(IndexOutcome {
                files: 3,
                parsed_files: 1,
                unparsed_files: 1,
                published: true,
            })
        }
        let fixture = tempdir().unwrap();
        let storage = fixture.path().join("storage");
        let user = fixture.path().join("user-aft.jsonc");
        let literal_path = standing_crate(fixture.path(), &user, r#"["search", "callgraph"]"#);
        let mut output = Vec::new();

        let exit = run_snapshot(
            Vec::new(),
            paths(fixture.path(), &user, &storage),
            one_unparsed,
            &mut output,
        )
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert_eq!(exit, IndexExit::Partial, "{output}");
        assert_eq!(exit.code(), 2);
        assert!(
            output.contains("kind=search status=success result_count=3"),
            "{output}"
        );
        assert!(
            output.contains(
                "kind=callgraph status=gap usable=true result_count=1 reason=\"callgraph could not parse 1 file(s)\""
            ),
            "{output}"
        );
        assert_eq!(
            strict(&storage, &literal_path, IndexKind::Search),
            Some(false)
        );
        assert_eq!(
            strict(&storage, &literal_path, IndexKind::Callgraph),
            Some(true),
            "partial output never clears the flag"
        );
    }

    #[test]
    fn data_layer_snapshot_that_cannot_open_its_store_fails_and_keeps_strict_state() {
        let fixture = tempdir().unwrap();
        let storage = fixture.path().join("storage");
        let user = fixture.path().join("user-aft.jsonc");
        let literal_path = standing_crate(fixture.path(), &user, r#"["search", "callgraph"]"#);
        // A file where the data layer's stores go: no family store opens.
        std::fs::create_dir_all(&storage).unwrap();
        std::fs::write(storage.join("data"), "").unwrap();
        let mut output = Vec::new();

        let exit = run_snapshot(
            Vec::new(),
            paths(fixture.path(), &user, &storage),
            aft::data_layer::surfaces::index_root,
            &mut output,
        )
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert_eq!(exit, IndexExit::Failure, "{output}");
        assert_eq!(exit.code(), 1);
        let identity = resolve_standing_root(&literal_path).unwrap();
        for kind in [IndexKind::Search, IndexKind::Callgraph] {
            assert!(
                output.contains(&format!(
                    "kind={} status=gap usable=false result_count=0 reason=",
                    kind.as_str()
                )),
                "{output}"
            );
            assert_eq!(strict(&storage, &literal_path, kind), Some(true));
            let dir = cache_dir_for(&storage, &identity.artifact_key, kind);
            assert!(
                !dir.exists(),
                "fell back to today's stores: {}",
                dir.display()
            );
        }
    }
}
