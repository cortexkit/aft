use aft_base::network_share::look;
use aft_base::path_identity::normalize_path;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, DirEntry, Metadata, ReadDir};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const MAX_METADATA_OPS: usize = 2_000;
const MAX_DIRECTORY_ENTRIES: usize = 50_000;
const MAX_TIME: Duration = Duration::from_millis(250);
const MAX_CONFIG_BYTES: usize = 1024 * 1024;

#[path = "typescript_config_inputs.rs"]
mod config;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Snapshot {
    digest: blake3::Hash,
    has_opaque_inputs: bool,
}

impl Snapshot {
    pub(super) fn reload_baseline(self) -> Option<blake3::Hash> {
        // An unchanged link or config does not prove that its target is unchanged.
        (!self.has_opaque_inputs).then_some(self.digest)
    }
}

pub(super) struct Probe {
    deadline: Instant,
    remaining_metadata_ops: usize,
    remaining_entries: usize,
    remaining_config_bytes: usize,
    canonical_dirs: HashMap<PathBuf, PathBuf>,
    directories: HashMap<(PathBuf, Option<PathBuf>), Snapshot>,
    config_inputs: config::ConfigInputs,
}

impl Probe {
    pub(super) fn new(deadline: Instant) -> Self {
        let time_limit = MAX_TIME;
        #[cfg(all(test, unix))]
        let time_limit = crate::inspect::test_support::take_next_typescript_probe_time_for_test()
            .unwrap_or(time_limit);
        Self {
            deadline: deadline.min(Instant::now() + time_limit),
            remaining_metadata_ops: MAX_METADATA_OPS,
            remaining_entries: MAX_DIRECTORY_ENTRIES,
            remaining_config_bytes: MAX_CONFIG_BYTES,
            canonical_dirs: HashMap::new(),
            directories: HashMap::new(),
            config_inputs: config::ConfigInputs::default(),
        }
    }

    fn check_deadline(&self) -> Option<()> {
        (Instant::now() < self.deadline).then_some(())
    }

    pub(super) fn remaining_time(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Keep the operation budgets across both passes, but don't charge time
    /// spent waiting for the server. No directory observations cross passes.
    pub(super) fn start_recheck(&mut self, deadline: Instant, remaining_time: Duration) {
        self.canonical_dirs.clear();
        self.directories.clear();
        self.config_inputs.clear_source_listings();
        self.deadline = deadline.min(Instant::now() + remaining_time);
    }

    fn charge_metadata_op(&mut self) -> Option<()> {
        self.check_deadline()?;
        self.remaining_metadata_ops = self.remaining_metadata_ops.checked_sub(1)?;
        Some(())
    }

    fn read_dir(&mut self, path: &Path) -> Option<ReadDir> {
        self.charge_metadata_op()?;
        look::read_dir(path).ok()
    }

    /// Name-only entries have a separate budget so a large install does not
    /// exhaust the allowance for opening directories and checking metadata.
    fn next_entry(&mut self, entries: &mut ReadDir) -> Option<Option<DirEntry>> {
        self.check_deadline()?;
        let Some(entry) = entries.next() else {
            return Some(None);
        };
        self.remaining_entries = self.remaining_entries.checked_sub(1)?;
        Some(Some(entry.ok()?))
    }

    /// `None` means the input set was not verified, not that it was empty.
    pub(super) fn snapshot(&mut self, project: &Path, boundary: &Path) -> Option<Snapshot> {
        // Config inputs are checked against resolved paths. Resolve both roots
        // too so aliases such as macOS /var and /private/var cannot disagree.
        let boundary = self.canonical_dir(boundary)?;
        let project = self.canonical_dir(project)?;
        if !project.starts_with(&boundary) {
            return None;
        }
        let mut hasher = blake3::Hasher::new();
        let mut has_opaque_inputs = false;
        for dir in project.ancestors() {
            self.check_deadline()?;
            let project_boundary = (dir == project.as_path()).then_some(boundary.as_path());
            let key = (dir.to_path_buf(), project_boundary.map(Path::to_path_buf));
            let inputs = match self.directories.get(&key) {
                Some(inputs) => *inputs,
                None => {
                    let inputs = self.directory(dir, project_boundary)?;
                    self.directories.insert(key, inputs);
                    inputs
                }
            };
            hash_path(&mut hasher, dir);
            hasher.update(inputs.digest.as_bytes());
            has_opaque_inputs |= inputs.has_opaque_inputs;
            if dir == boundary.as_path() {
                break;
            }
        }
        self.check_deadline()?;
        Some(Snapshot {
            digest: hasher.finalize(),
            has_opaque_inputs,
        })
    }

    fn canonical_dir(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(resolved) = self.canonical_dirs.get(path) {
            return Some(resolved.clone());
        }
        self.charge_metadata_op()?;
        let resolved = normalize_path(&look::canonicalize(path).ok()?);
        self.canonical_dirs
            .insert(path.to_path_buf(), resolved.clone());
        Some(resolved)
    }

    fn directory(&mut self, dir: &Path, project_boundary: Option<&Path>) -> Option<Snapshot> {
        let mut entries = self.read_dir(dir)?;
        let mut records = BTreeMap::new();
        while let Some(entry) = self.next_entry(&mut entries)? {
            let name = entry.file_name();
            let name = name.to_str().unwrap_or_default();
            if is_project_input(name) || (project_boundary.is_some() && is_declaration_name(name)) {
                self.charge_metadata_op()?;
                let metadata = entry.metadata().ok()?;
                if metadata.is_symlink() {
                    return None;
                }
                if metadata.is_file() {
                    records.insert(entry.path(), metadata);
                }
            }
        }
        let (scopes, mut has_opaque_inputs) =
            self.node_modules(&dir.join("node_modules"), &mut records)?;
        let mut hasher = blake3::Hasher::new();
        if let Some(boundary) = project_boundary {
            // tsconfig.json wins over jsconfig.json when both are present.
            if let Some(config) = ["tsconfig.json", "jsconfig.json"]
                .iter()
                .map(|name| dir.join(name))
                .find(|path| records.contains_key(path))
            {
                has_opaque_inputs |= self.explicit_config_inputs(&mut hasher, &config, boundary)?;
            }
        }
        hasher.update(scopes.as_bytes());
        for (path, metadata) in records {
            hash_path(&mut hasher, &path);
            hasher.update(&metadata.len().to_le_bytes());
            hash_mtime(&mut hasher, metadata.modified().ok()?);
        }
        Some(Snapshot {
            digest: hasher.finalize(),
            has_opaque_inputs,
        })
    }

    fn node_modules(
        &mut self,
        dir: &Path,
        records: &mut BTreeMap<PathBuf, Metadata>,
    ) -> Option<(blake3::Hash, bool)> {
        self.charge_metadata_op()?;
        let metadata = match fs::symlink_metadata(dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Some((blake3::hash(b""), false))
            }
            Err(_) => return None,
        };
        if metadata.is_symlink() {
            // Record the link itself, but never open the dependency directory it names.
            self.charge_metadata_op()?;
            let target = fs::read_link(dir).ok()?;
            records.insert(dir.to_path_buf(), metadata);
            let mut hasher = blake3::Hasher::new();
            hash_path(&mut hasher, &target);
            return Some((hasher.finalize(), true));
        }
        if !metadata.is_dir() {
            return None;
        }
        records.insert(dir.to_path_buf(), metadata);
        let mut scopes = BTreeMap::new();
        let mut entries = self.read_dir(dir)?;
        while let Some(entry) = self.next_entry(&mut entries)? {
            if !entry.file_name().as_encoded_bytes().starts_with(b"@") {
                continue;
            }
            self.charge_metadata_op()?;
            let metadata = entry.metadata().ok()?;
            if metadata.is_symlink() {
                return None;
            }
            if metadata.is_dir() {
                let path = entry.path();
                scopes.insert(path.clone(), self.scope_membership(&path)?);
                records.insert(path, metadata);
            }
        }
        let mut hasher = blake3::Hasher::new();
        for (scope, membership) in scopes {
            hash_path(&mut hasher, &scope);
            hasher.update(membership.as_bytes());
        }
        Some((hasher.finalize(), false))
    }

    fn scope_membership(&mut self, scope: &Path) -> Option<blake3::Hash> {
        // Windows directory enumeration can return stale attributes for the
        // scope itself. Read its child names without following package links.
        let mut entries = self.read_dir(scope)?;
        let mut names = Vec::new();
        while let Some(entry) = self.next_entry(&mut entries)? {
            names.push(entry.file_name());
        }
        names.sort_unstable();
        let mut hasher = blake3::Hasher::new();
        for name in names {
            hash_path(&mut hasher, Path::new(&name));
        }
        Some(hasher.finalize())
    }
}

fn is_project_input(name: &str) -> bool {
    (name.starts_with("tsconfig") && name.ends_with(".json"))
        || matches!(
            name,
            "jsconfig.json"
                | "package.json"
                | "bun.lock"
                | "bun.lockb"
                | "package-lock.json"
                | "pnpm-lock.yaml"
                | "yarn.lock"
        )
}

fn is_declaration_name(name: &str) -> bool {
    [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

fn hash_path(hasher: &mut blake3::Hasher, path: &Path) {
    let path = path.as_os_str().as_encoded_bytes();
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path);
}

fn hash_mtime(hasher: &mut blake3::Hasher, time: SystemTime) {
    let (sign, age) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(age) => (0, age),
        Err(error) => (1, error.duration()),
    };
    hasher.update(&[sign]);
    hasher.update(&age.as_secs().to_le_bytes());
    hasher.update(&age.subsec_nanos().to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe() -> Probe {
        let mut probe = Probe::new(Instant::now() + Duration::from_secs(5));
        // Production caps each pass at MAX_TIME; a loaded Windows runner can
        // exceed it on these small trees. Tests of the time cap set it themselves.
        probe.deadline = Instant::now() + Duration::from_secs(30);
        probe
    }

    #[cfg(unix)]
    #[test]
    fn linked_node_modules_can_confirm_a_reload_but_cannot_skip_one() {
        use std::os::unix::fs::symlink;

        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let modules = project.path().join("node_modules");
        let snapshot = || probe().snapshot(project.path(), project.path()).unwrap();
        symlink(external.path(), &modules).unwrap();
        let initial = snapshot();
        assert!(initial.reload_baseline().is_none());

        fs::create_dir(external.path().join("@scope")).unwrap();
        assert_eq!(snapshot(), initial);

        fs::remove_file(&modules).unwrap();
        symlink(external.path().join("@scope"), &modules).unwrap();
        assert_ne!(snapshot(), initial);
    }

    #[test]
    fn tracks_ancestor_install_and_project_declarations_without_recursing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let project = root.join("workers/ops");
        let scope = root.join("node_modules/@workspace");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::create_dir_all(&scope).unwrap();
        let snapshot = || probe().snapshot(&project, root).unwrap();
        let initial = snapshot();
        fs::write(project.join("src/not-top-level.d.ts"), "").unwrap();
        fs::write(root.join("not-in-project.d.ts"), "").unwrap();
        assert_eq!(snapshot(), initial);

        fs::create_dir(scope.join("access-auth")).unwrap();
        let installed = snapshot();
        assert_ne!(
            installed, initial,
            "adding a scoped package must change the ancestor stamp"
        );

        fs::write(project.join("worker-configuration.d.ts"), "").unwrap();
        let generated = snapshot();
        assert_ne!(generated, installed);
        fs::write(root.join("bun.lockb"), "").unwrap();
        assert_ne!(snapshot(), generated);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tracks_scoped_package_membership_when_directory_metadata_matches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let scope = root.join("node_modules/@workspace");
        fs::create_dir_all(scope.join("package-a")).unwrap();
        let handle = fs::File::open(&scope).unwrap();
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let restore_mtime = || {
            handle
                .set_times(fs::FileTimes::new().set_modified(mtime))
                .unwrap();
        };
        restore_mtime();
        let old_metadata = handle.metadata().unwrap();
        let initial = probe().snapshot(root, root).unwrap();

        // A same-length rename keeps the directory size stable; restore the
        // timestamp to model enumeration returning unchanged attributes.
        fs::rename(scope.join("package-a"), scope.join("package-b")).unwrap();
        restore_mtime();
        let new_metadata = handle.metadata().unwrap();
        assert_eq!(new_metadata.len(), old_metadata.len());
        assert_eq!(
            new_metadata.modified().unwrap(),
            old_metadata.modified().unwrap()
        );
        let renamed = probe().snapshot(root, root).unwrap();
        assert_ne!(
            renamed, initial,
            "package names changed under an unchanged @scope stamp"
        );
    }

    #[test]
    fn exhausted_metadata_budget_cannot_certify_a_partial_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("tsconfig.json"), "{}").unwrap();
        let mut bounded = probe();
        bounded.remaining_metadata_ops = 3;
        assert!(bounded.snapshot(root, root).is_none());
    }

    #[test]
    fn exhausted_directory_entry_budget_cannot_certify_a_partial_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let modules = root.join("node_modules");
        fs::create_dir_all(modules.join("package-a")).unwrap();
        fs::create_dir(modules.join("package-b")).unwrap();
        let mut bounded = probe();
        // One entry for node_modules and only one of its two children.
        bounded.remaining_entries = 2;
        assert!(bounded.snapshot(root, root).is_none());
    }

    #[test]
    fn scoped_package_names_use_the_shared_directory_entry_budget() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("node_modules/@workspace/package-a")).unwrap();
        let mut bounded = probe();
        // The root and module directory consume both entries before the scope is read.
        bounded.remaining_entries = 2;
        assert!(bounded.snapshot(root, root).is_none());
    }

    #[test]
    fn recheck_does_not_restore_the_operation_budget() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut bounded = probe();
        // Resolve the shared root, list it, then check for node_modules.
        bounded.remaining_metadata_ops = 3;
        assert!(bounded.snapshot(root, root).is_some());
        bounded.start_recheck(Instant::now() + MAX_TIME, MAX_TIME);
        assert!(bounded.snapshot(root, root).is_none());
    }

    #[test]
    fn tracks_literal_include_and_files_from_a_local_extended_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config_dir = root.join("configs");
        let generated = root.join("generated");
        let ignored = root.join("ignored");
        for dir in [&config_dir, &generated, &ignored] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(
            root.join("tsconfig.json"),
            r#"{"extends":"./configs/base"}"#,
        )
        .unwrap();
        let parent = config_dir.join("base.json");
        fs::write(
            &parent,
            r#"{
                "include":["../generated/runtime.d.mts","../ignored/**/*.d.ts"],
                "files":["../generated/bindings.d.cts"]
            }"#,
        )
        .unwrap();
        let snapshot = || probe().snapshot(root, root).unwrap();
        let initial = snapshot();
        fs::write(ignored.join("not-walked.d.ts"), "").unwrap();
        assert_eq!(snapshot(), initial);
        fs::write(generated.join("runtime.d.mts"), "").unwrap();
        let runtime = snapshot();
        assert_ne!(runtime, initial, "literal include appeared");
        fs::write(generated.join("bindings.d.cts"), "").unwrap();
        let bindings = snapshot();
        assert_ne!(bindings, runtime, "literal files entry appeared");
        fs::write(
            generated.join("bindings.d.cts"),
            "export declare const binding: number;",
        )
        .unwrap();
        let edited = snapshot();
        assert_ne!(edited, bindings, "a declaration edit changes the stamp");
        fs::write(parent, r#"{"include":["../generated/runtime.d.mts"]}"#).unwrap();
        assert_ne!(snapshot(), edited, "extended config changed");
    }

    #[test]
    fn opaque_extended_config_preserves_other_project_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("configs")).unwrap();
        fs::create_dir(root.join("generated")).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"extends":"./configs/base.json","files":["generated/runtime.d.ts"]}"#,
        )
        .unwrap();
        // UTF-16LE with a BOM. The probe can hash it without decoding it.
        fs::write(
            root.join("configs/base.json"),
            [0xff, 0xfe, b'{', 0, b'}', 0],
        )
        .unwrap();
        let snapshot = || probe().snapshot(root, root).unwrap();
        let initial = snapshot();
        assert_eq!(snapshot(), initial);
        assert!(initial.reload_baseline().is_none());
        fs::write(root.join("generated/runtime.d.ts"), "").unwrap();
        assert_ne!(snapshot(), initial, "parsed paths are still tracked");
    }

    #[test]
    fn recheck_reuses_only_parsed_configs_with_unchanged_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config = root.join("tsconfig.json");
        fs::write(&config, "{}").unwrap();
        let mut bounded = probe();
        bounded.remaining_config_bytes = 3;
        let initial = bounded.snapshot(root, root).unwrap();
        bounded.start_recheck(Instant::now() + MAX_TIME, MAX_TIME);
        assert_eq!(bounded.snapshot(root, root), Some(initial));
        assert_eq!(bounded.remaining_config_bytes, 1);

        fs::write(config, r#"{"files":[]}"#).unwrap();
        bounded.start_recheck(Instant::now() + MAX_TIME, MAX_TIME);
        assert!(bounded.snapshot(root, root).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolves_project_config_against_the_real_workspace_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let real = root.join("workspace");
        let alias = root.join("workspace-alias");
        let project = real.join("test");
        fs::create_dir_all(&project).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        fs::write(
            project.join("tsconfig.json"),
            r#"{"include":["../generated/runtime.d.mts"]}"#,
        )
        .unwrap();
        let original = probe().snapshot(&project, &real).unwrap();
        assert_eq!(
            probe().snapshot(&alias.join("test"), &alias),
            Some(original),
            "a workspace alias must not make its own config look out of bounds"
        );
        assert_eq!(probe().snapshot(&project, &alias), Some(original));

        let generated = real.join("generated");
        fs::create_dir(&generated).unwrap();
        fs::write(generated.join("runtime.d.mts"), "").unwrap();
        assert_ne!(
            probe().snapshot(&alias.join("test"), &alias).unwrap(),
            original
        );

        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(outside, real.join("escape")).unwrap();
        assert!(probe().snapshot(&alias.join("escape"), &alias).is_none());
    }

    #[test]
    fn recheck_tracks_missing_literal_sources_but_not_ordinary_source_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"files":["src/existing.ts","src/generated.ts"],"include":["src/later.mts"]}"#,
        )
        .unwrap();
        fs::write(src.join("existing.ts"), "").unwrap();
        let mut current = probe();
        let initial = current.snapshot(root, root).unwrap();
        fs::write(src.join("existing.ts"), "export const value = true;").unwrap();
        current.start_recheck(Instant::now() + MAX_TIME, MAX_TIME);
        assert_eq!(current.snapshot(root, root), Some(initial));

        fs::write(src.join("generated.ts"), "").unwrap();
        current.start_recheck(Instant::now() + MAX_TIME, MAX_TIME);
        let generated = current.snapshot(root, root).unwrap();
        assert_ne!(generated, initial, "missing files entry appeared");
        fs::write(src.join("later.mts"), "").unwrap();
        current.start_recheck(Instant::now() + MAX_TIME, MAX_TIME);
        assert_ne!(
            current.snapshot(root, root).unwrap(),
            generated,
            "missing include appeared"
        );
    }

    #[test]
    fn child_types_replace_inherited_types() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let project = root.join("test");
        let generated = root.join("generated");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&generated).unwrap();
        fs::write(
            root.join("base.json"),
            r#"{"compilerOptions":{"types":["../generated/parent.d.ts"]}}"#,
        )
        .unwrap();
        fs::write(
            project.join("tsconfig.json"),
            r#"{"extends":"../base.json","compilerOptions":{"types":["../generated/child.d.ts"]}}"#,
        )
        .unwrap();
        let snapshot = || probe().snapshot(&project, root).unwrap();
        let initial = snapshot();
        fs::write(generated.join("parent.d.ts"), "").unwrap();
        assert_eq!(snapshot(), initial, "overridden types must not be inputs");
        fs::write(generated.join("child.d.ts"), "").unwrap();
        assert_ne!(snapshot(), initial, "the child's type input appeared");
    }

    #[test]
    #[ignore = "manual no-change metadata probe measurement"]
    fn measure_no_change_probe_on_large_install() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let modules = root.join("node_modules");
        fs::create_dir(&modules).unwrap();
        for i in 0..5_000 {
            let name = if i < 5 {
                format!("@scope{i:04}")
            } else {
                format!("package{i:04}")
            };
            fs::create_dir(modules.join(name)).unwrap();
        }
        let projects = (0..20)
            .map(|i| {
                let path = root.join(format!("worker{i:02}"));
                fs::create_dir(&path).unwrap();
                fs::write(path.join("tsconfig.json"), "{}").unwrap();
                fs::write(path.join("worker-configuration.d.ts"), "").unwrap();
                path
            })
            .collect::<Vec<_>>();
        let snapshots = |probe: &mut Probe| {
            projects
                .iter()
                .map(|project| probe.snapshot(project, root).unwrap())
                .collect::<Vec<_>>()
        };
        let baseline = snapshots(&mut probe());
        let start = Instant::now();
        let mut checked = probe();
        let before = snapshots(&mut checked);
        checked.start_recheck(Instant::now() + MAX_TIME, checked.remaining_time());
        let after = snapshots(&mut checked);
        let elapsed = start.elapsed();
        assert_eq!(before, baseline);
        assert_eq!(after, baseline);
        eprintln!("two-pass no-change TypeScript metadata probe: {elapsed:?} (20 projects, 5,000 module entries including 5 scopes)");
    }
}
