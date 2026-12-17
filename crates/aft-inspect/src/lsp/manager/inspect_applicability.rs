use super::*;
use crate::lsp::tsconfig_membership::TsconfigMembershipCache;

/// A file can select several producers. Cache the associations along with the
/// discovery result so overlapping roots and duplicate watcher events count once.
#[derive(Clone, Debug, Default)]
pub(super) struct InspectFiles(Arc<HashMap<PathBuf, Vec<ServerKey>>>);

impl InspectFiles {
    pub(super) fn add(&mut self, file: &Path, key: &ServerKey) {
        let keys = Arc::make_mut(&mut self.0)
            .entry(file.to_path_buf())
            .or_default();
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }

    pub(super) fn counts(&self) -> HashMap<ServerKey, usize> {
        let mut counts = HashMap::new();
        for key in self.0.values().flatten() {
            *counts.entry(key.clone()).or_default() += 1;
        }
        counts
    }
}

#[cfg(all(test, target_os = "linux"))]
impl ApplicabilityWalk {
    pub(in crate::lsp) fn into_heap_probe_parts(
        self,
    ) -> (Arc<HashMap<PathBuf, Vec<ServerKey>>>, impl FnOnce()) {
        let Self {
            inspect_files: InspectFiles(files),
            candidates,
            markers,
            ..
        } = self;
        (files, move || drop((candidates, markers)))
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
        for (file, keys) in Arc::make_mut(&mut walk.inspect_files.0) {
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
        let is_test_tree = |path: &Path| {
            let relative = path
                .strip_prefix(&project_root)
                .unwrap_or(path)
                .to_string_lossy();
            crate::inspect::job::is_test_tree_file(&relative)
        };
        // A scope naming a fixture file or a directory inside the fixture
        // tree requests that code explicitly, even without includeTests.
        let explicit_test_scopes = scope_roots
            .into_iter()
            .flatten()
            .map(|path| crate::path_identity::canonicalize_normalized(path))
            .filter(|path| is_test_tree(path))
            .collect::<Vec<_>>();
        let mut examples = HashMap::new();
        for (path, keys) in &*walk.inspect_files.0 {
            if is_test_tree(path)
                && !explicit_test_scopes
                    .iter()
                    .any(|scope| path.starts_with(scope))
            {
                continue;
            }
            for key in keys {
                examples.entry(key).or_insert(path);
            }
        }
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
        if self.files.0.contains_key(path) {
            Arc::make_mut(&mut self.files.0).remove(path);
        }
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
