use super::*;
use crate::lsp::applicability_snapshot::{is_test_tree, CompactSnapshot, InspectFileMap};
use crate::lsp::tsconfig_membership::TsconfigMembershipCache;
use aft_store::heap::{HeapBytes, Seen};

/// A file can select several producers. Cache the associations along with the
/// discovery result so overlapping roots and duplicate watcher events count once.
#[derive(Clone, Debug)]
pub(super) enum InspectFiles {
    Mutable(Arc<InspectFileMap>),
    Compact(Arc<CompactSnapshot>),
}

impl Default for InspectFiles {
    fn default() -> Self {
        Self::Mutable(Arc::default())
    }
}

impl InspectFiles {
    fn mutable(&mut self) -> &mut InspectFileMap {
        if let Self::Compact(index) = self {
            *self = Self::Mutable(Arc::new(index.unpack_files()));
        }
        match self {
            Self::Mutable(files) => Arc::make_mut(files),
            Self::Compact(_) => unreachable!(),
        }
    }

    pub(super) fn add(&mut self, file: &Path, key: &ServerKey) {
        let keys = self.mutable().entry(file.to_path_buf()).or_default();
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }

    pub(super) fn counts(&self) -> HashMap<ServerKey, usize> {
        let files = match self {
            Self::Compact(index) => return index.counts(),
            Self::Mutable(files) => files,
        };
        let mut counts = HashMap::new();
        for key in files.values().flatten() {
            *counts.entry(key.clone()).or_default() += 1;
        }
        counts
    }

    fn remove(&mut self, path: &Path) {
        let contains = match self {
            Self::Mutable(files) => files.contains_key(path),
            Self::Compact(index) => index.contains_file(path),
        };
        if contains {
            self.mutable().remove(path);
        }
    }
}

impl ApplicabilityWalk {
    pub(in crate::lsp) fn retained_answer_bytes(&self) -> usize {
        // The shared file index is charged separately, together with the
        // watcher data using the same path table.
        let mut seen = Seen::new();
        self.candidates.heap_bytes(&mut seen) + self.markers.heap_bytes(&mut seen)
    }

    pub(in crate::lsp) fn files_for_compaction(&self) -> std::borrow::Cow<'_, InspectFileMap> {
        match &self.inspect_files {
            InspectFiles::Mutable(files) => std::borrow::Cow::Borrowed(files),
            InspectFiles::Compact(index) => std::borrow::Cow::Owned(index.unpack_files()),
        }
    }

    pub(in crate::lsp) fn shares_index(&self, snapshot: &Arc<CompactSnapshot>) -> bool {
        matches!(&self.inspect_files, InspectFiles::Compact(index) if Arc::ptr_eq(index, snapshot))
    }

    pub(in crate::lsp) fn use_compact_index(&mut self, snapshot: Arc<CompactSnapshot>) {
        self.inspect_files = InspectFiles::Compact(snapshot);
    }
}

aft_store::heap_bytes_of_fields!(ApplicableServerCandidate {
    key,
    definition,
    source_file
});
aft_store::heap_bytes_of_fields!(ServerKey { kind, root });

impl HeapBytes for ServerDef {
    fn heap_bytes(&self, seen: &mut Seen) -> usize {
        self.kind.heap_bytes(seen)
            + self.name.heap_bytes(seen)
            + self.extensions.heap_bytes(seen)
            + self.binary.heap_bytes(seen)
            + self.args.heap_bytes(seen)
            + self.root_markers.heap_bytes(seen)
            + self.priority_root_markers.heap_bytes(seen)
            + self.env.heap_bytes(seen)
            + self
                .initialization_options
                .as_ref()
                .map_or(0, json_heap_bytes)
    }
}

impl HeapBytes for ServerKind {
    fn heap_bytes(&self, seen: &mut Seen) -> usize {
        match self {
            Self::TypeScript(Some(value)) | Self::TypeScriptNative(value) | Self::Custom(value) => {
                value.heap_bytes(seen)
            }
            _ => 0,
        }
    }
}

fn json_heap_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::String(string) => string.capacity(),
        Value::Array(values) => {
            values.capacity() * size_of::<Value>()
                + values.iter().map(json_heap_bytes).sum::<usize>()
        }
        Value::Object(entries) => entries
            .iter()
            .map(|(key, value)| {
                size_of::<(String, Value)>() + key.capacity() + json_heap_bytes(value)
            })
            .sum(),
        _ => 0,
    }
}

impl ApplicableServerSnapshot {
    /// Attempt the largest in-scope producers first; ties keep the stable
    /// kind and workspace ordering used by discovery.
    pub fn prioritize_for_inspect(&mut self) {
        let counts = &self.file_counts;
        self.server_keys.sort_by(|left, right| {
            counts
                .get(right)
                .copied()
                .unwrap_or(0)
                .cmp(&counts.get(left).copied().unwrap_or(0))
                .then_with(|| server_key_sort(left, right))
        });
    }

    pub fn inspect_file_counts(&self) -> &HashMap<ServerKey, usize> {
        &self.file_counts
    }
}

/// Discover producers from the same file inventory as normal LSP discovery,
/// but don't spend a slot on a nested root made up entirely of excluded tests.
pub fn walk_inspect_area(
    project_root: &Path,
    scope_roots: Option<&[PathBuf]>,
    config: &Config,
    deadline: Instant,
    include_tests: bool,
    approved_folders: &[PathBuf],
) -> Result<ApplicabilityWalk, ApplicabilityResolutionError> {
    let mut walk = walk_applicable_area_with_tests(
        project_root,
        scope_roots,
        config,
        Some(deadline),
        include_tests,
        approved_folders,
    )?;
    if scope_roots.is_some()
        && walk
            .candidates
            .iter()
            .any(|entry| entry.key.kind.is_typescript())
    {
        // A scoped file excluded by its config must not start TypeScript (and
        // report a startup failure) just because another producer can check it.
        let mut membership = TsconfigMembershipCache::new();
        let mut examples = HashMap::new();
        for (file, keys) in walk.inspect_files.mutable() {
            if Instant::now() >= deadline {
                return Err(ApplicabilityResolutionError::RequestDeadline {
                    root: project_root.to_path_buf(),
                });
            }
            keys.retain(|key| !membership.excludes_producer(file, key));
            for key in keys.iter().filter(|key| key.kind.is_typescript()) {
                examples.entry(key.clone()).or_insert(file);
            }
        }
        walk.candidates.retain_mut(|candidate| {
            if !candidate.key.kind.is_typescript() {
                return true;
            }
            let Some(file) = examples.get(&candidate.key) else {
                return false;
            };
            candidate.source_file.clone_from(file);
            true
        });
    }
    if !include_tests {
        let project_root = crate::path_identity::canonicalize_normalized(project_root);
        // A scope naming a fixture file or a directory inside the fixture
        // tree requests that code explicitly, even without includeTests.
        let explicit_test_scopes = scope_roots
            .into_iter()
            .flatten()
            .map(|path| crate::path_identity::canonicalize_normalized(path))
            .filter(|path| is_test_tree(&project_root, path))
            .collect::<Vec<_>>();
        let examples = match &walk.inspect_files {
            // Only default, unscoped walks are compacted, so no explicit
            // test scope can override these examples.
            InspectFiles::Compact(index) => index.source_examples(),
            InspectFiles::Mutable(files) => {
                let mut examples = HashMap::new();
                for (path, keys) in &**files {
                    if is_test_tree(&project_root, path)
                        && !explicit_test_scopes
                            .iter()
                            .any(|scope| path.starts_with(scope))
                    {
                        continue;
                    }
                    for key in keys {
                        examples.entry(key.clone()).or_insert_with(|| path.clone());
                    }
                }
                examples
            }
        };
        walk.candidates.retain_mut(|candidate| {
            if candidate.key.root == project_root {
                true
            } else if let Some(path) = examples.get(&candidate.key) {
                candidate.source_file.clone_from(path);
                true
            } else {
                false
            }
        });
    }
    Ok(walk)
}

pub(super) fn walk_applicable_area_with_tests(
    project_root: &Path,
    scope_roots: Option<&[PathBuf]>,
    config: &Config,
    deadline: Option<Instant>,
    include_tests: bool,
    approved_folders: &[PathBuf],
) -> Result<ApplicabilityWalk, ApplicabilityResolutionError> {
    let root = crate::path_identity::canonicalize_normalized(project_root);
    let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(10));
    let mut config = config.clone();
    if let Some(config_root) = &config.project_root {
        config.project_root = Some(if config_root == project_root {
            root.clone()
        } else {
            crate::path_identity::canonicalize_normalized(config_root)
        });
    }
    let unscoped = scope_roots.is_none_or(|roots| roots.is_empty());
    // The full-project walk is shared across sessions and always stays local.
    let approved_folders = if unscoped { &[][..] } else { approved_folders };
    if config.project_root.is_none() && !approved_folders.is_empty() {
        config.project_root = Some(root.clone());
    }
    let scan = || {
        walk_applicable_area_uncached(
            &root,
            scope_roots,
            &config,
            deadline,
            APPLICABILITY_WALK_ENTRY_LIMIT,
            crate::lsp::roots::RootPathMode::WalkEntry,
            include_tests,
            approved_folders,
        )
    };
    if !include_tests && unscoped {
        super::super::applicability_cache::shared().walk(&root, &config, deadline, scan)
    } else {
        scan()
    }
}

/// Check whether a topology change preserves the discovered server set and
/// markers. If it does, update just the inventory used to rank those servers.
pub(in crate::lsp) struct ApplicabilityTopologyCheck<'a> {
    walk: &'a ApplicabilityWalk,
    root: &'a Path,
    keys: HashSet<ServerKey>,
    resolver: crate::lsp::registry::WalkServerResolver<'a>,
    files: InspectFiles,
}

impl<'a> ApplicabilityTopologyCheck<'a> {
    pub(in crate::lsp) fn new(
        walk: &'a ApplicabilityWalk,
        root: &'a Path,
        config: &'a Config,
    ) -> Self {
        Self {
            walk,
            root,
            keys: walk
                .candidates
                .iter()
                .map(|candidate| candidate.key.clone())
                .collect(),
            resolver: crate::lsp::registry::WalkServerResolver::new(
                config,
                crate::lsp::roots::RootPathMode::WalkEntry,
            ),
            files: walk.inspect_files.clone(),
        }
    }

    pub(in crate::lsp) fn absorbs_present_file(&mut self, file: &Path) -> bool {
        let Ok(relative) = file.strip_prefix(self.root) else {
            return true;
        };
        for (index, component) in relative.components().enumerate() {
            let name = component.as_os_str().to_string_lossy();
            if name.starts_with('.') || crate::lsp::roots::skip_in_server_walk(&name, index + 1) {
                return true;
            }
        }
        if self.resolver.marker_servers(file).next().is_some() {
            return false;
        }
        let mut covered = true;
        self.resolver
            .for_each_file_server(file, |definition, root| {
                let key = ServerKey {
                    kind: definition.kind.clone(),
                    root: root.to_path_buf(),
                };
                covered &= self.keys.contains(&key);
                self.files.add(file, &key);
            });
        covered
    }

    pub(in crate::lsp) fn survives_removed_path(&mut self, path: &Path) -> bool {
        self.files.remove(path);
        !self
            .walk
            .candidates
            .iter()
            .any(|candidate| candidate.source_file.starts_with(path))
            && !self
                .walk
                .markers
                .values()
                .any(|(_, dir, name)| dir.join(name).starts_with(path))
    }

    pub(in crate::lsp) fn finish(self) -> ApplicabilityWalk {
        ApplicabilityWalk {
            inspect_files: self.files,
            ..self.walk.clone()
        }
    }
}

impl LspManager {
    /// Whether a language server runs or starts here, or has left reports,
    /// current ones or not, so that which servers apply decides what the status bar counts.
    #[doc(hidden)]
    pub fn produces_diagnostics(&self) -> bool {
        !self.clients.is_empty() || self.has_pending_startups() || !self.diagnostics.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_python_uses_the_approved_folder_without_a_project_marker() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let session = root.join("session");
        let approved = root.join("approved");
        std::fs::create_dir(&session).unwrap();
        std::fs::create_dir(&approved).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = 'parent'\n").unwrap();
        let file = approved.join("script.py");
        std::fs::write(&file, "answer = 42\n").unwrap();
        let config = Config {
            project_root: Some(session.clone()),
            ..Config::default()
        };
        let candidates = |folders| {
            walk_inspect_area(
                &session,
                Some(std::slice::from_ref(&file)),
                &config,
                Instant::now() + Duration::from_secs(5),
                false,
                folders,
            )
            .unwrap()
            .candidates
            .into_iter()
            .map(|candidate| candidate.key)
            .collect::<Vec<_>>()
        };
        assert!(candidates(&[]).is_empty());
        assert_eq!(
            candidates(std::slice::from_ref(&approved)),
            vec![ServerKey {
                kind: ServerKind::Python,
                root: approved.clone()
            }],
        );
    }

    #[test]
    fn inspect_prioritizes_source_counts_and_skips_fixture_only_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::create_dir(root.join(".git")).unwrap();
        for crate_dir in [
            root.clone(),
            root.join("tests/corpus/fixture"),
            root.join("tests/fixtures/fixture"),
            root.join("tools/helper"),
        ] {
            std::fs::create_dir_all(crate_dir.join("src")).unwrap();
            std::fs::write(
                crate_dir.join("Cargo.toml"),
                "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
            )
            .unwrap();
            std::fs::write(crate_dir.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        }
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("entry.sh"), "#!/bin/bash\n").unwrap();
        let config = Config::default();
        let mut manager = LspManager::new();
        for kind in [ServerKind::Rust, ServerKind::Bash] {
            manager.override_binary(kind, crate::fake_lsp_test_helper::fake_server_binary());
        }
        let plan = |include_tests| {
            let walk = walk_inspect_area(
                &root,
                None,
                &config,
                Instant::now() + Duration::from_secs(5),
                include_tests,
                &[],
            )
            .unwrap();
            let mut snapshot = manager.classify_applicable_servers(walk, &config);
            snapshot.prioritize_for_inspect();
            snapshot
        };
        let default = plan(false);
        assert_eq!(
            default.server_keys[0],
            ServerKey {
                kind: ServerKind::Rust,
                root: root.clone()
            }
        );
        assert_eq!(default.inspect_file_counts()[&default.server_keys[0]], 2);
        assert!(default
            .server_keys
            .iter()
            .any(|key| key.root == root.join("tools/helper")));
        let included = plan(true);
        for excluded in ["tests/corpus/fixture", "tests/fixtures/fixture"] {
            assert!(!default
                .server_keys
                .iter()
                .any(|key| key.root == root.join(excluded)));
            assert!(included
                .server_keys
                .iter()
                .any(|key| key.root == root.join(excluded)));
        }
    }
}
