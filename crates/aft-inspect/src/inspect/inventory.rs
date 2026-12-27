//! A request-local census shared by freshness checks, Tier-2 jobs and manifest hashing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[cfg(test)]
mod seed_tests;
use std::sync::{Arc, Mutex};

use super::entry_points;
use super::job::canonicalize_normalized;
use crate::cache_freshness::SourceStamp;

#[derive(Debug)]
#[doc(hidden)]
pub struct InspectInventory {
    root: PathBuf,
    pub sources: Vec<PathBuf>,
    pub manifests: Vec<PathBuf>,
    // The source-only inventory used for background job admission cannot
    // answer entry-point discovery, even when it lists every source file.
    pub(super) implicit_entry_points: Option<Vec<PathBuf>>,
    /// Each source's state as the request's opening census read it, without a
    /// content hash. Empty for an inventory that was never part of a census.
    stamps: HashMap<PathBuf, SourceStamp>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn inspect_inventory_preserves_both_walks_and_their_directory_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(temp.path());
        write(&root, "src/main.rs", "fn main() {}\n");
        write(&root, "pkg/package.json", "{}");
        write(&root, "pkg/lib.ts", "export const value = 1;\n");
        write(&root, "Cargo.toml", "[workspace]\n");
        write(&root, "go/go.mod", "module fixture\n");
        write(&root, "target/package.json", "{}");
        write(&root, ".hidden/package.json", "{}");
        write(&root, "ignored/package.json", "{}");
        write(&root, "aftignored/package.json", "{}");
        write(&root, ".gitignore", "ignored/\n");
        write(&root, ".aftignore", "aftignored/\n");
        // Manifest discovery admits a visible storage directory, but source
        // enumeration must not descend into it, even through the shared walk.
        write(&root, "storage/pkg/package.json", "{}");
        write(
            &root,
            "storage/pkg/internal.ts",
            "export const internal = 1;\n",
        );
        crate::project_content::register_storage_root(&root.join("storage"));
        let mut sources = crate::callgraph::walk_project_files(
            &root,
            if crate::data_layer::read_fence::active() {
                crate::project_walk::IgnoreFileAccess::Fenced
            } else {
                crate::project_walk::IgnoreFileAccess::Allowed
            },
        )
        .collect::<Vec<_>>();
        sources.sort();
        let manifests = entry_points::collect_entry_point_manifests(&root);
        let inventory = Arc::new(InspectInventory::collect(&root, || true));
        assert_eq!(inventory.sources, sources);
        assert_eq!(inventory.manifests, manifests);
        assert!(inventory
            .manifests
            .contains(&root.join("storage/pkg/package.json")));
        assert!(!inventory
            .sources
            .contains(&root.join("storage/pkg/internal.ts")));
        let _guard = inventory.install();
        assert_eq!(
            entry_points::collect_entry_point_manifests(&root),
            manifests
        );
        let other = tempfile::tempdir().unwrap();
        assert!(current(other.path()).is_none());
    }

    /// The index store's members, filtered by the walks' own rules, list
    /// exactly the sources and manifests the shared walk finds, across every
    /// rule where the two could part: hidden paths, ignore files, the walks'
    /// skipped folders, manifests the source walk skips, AFT's own storage
    /// and files, symlinks, oversize sources and non-source files. A change
    /// recorded after the publication shows up as the walk sees it.
    #[test]
    fn inventory_from_the_index_store_lists_what_the_walk_lists() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(temp.path());
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap()
            .success());
        for (path, contents) in [
            ("src/main.rs", "fn main() {}\n"),
            ("src/.hidden.rs", "fn hidden() {}\n"),
            (".github/tool.py", "x = 1\n"),
            ("pkg/package.json", "{}"),
            ("pkg/lib.ts", "export const value = 1;\n"),
            ("pkg/dist/package.json", "{}"),
            ("pkg/dist/out.js", "export {};\n"),
            ("build/gen.rs", "fn generated() {}\n"),
            ("node_modules/dep/package.json", "{}"),
            ("node_modules/dep/index.js", "module.exports = 1;\n"),
            ("target/debug/x.rs", "fn x() {}\n"),
            ("venv/lib.py", "y = 1\n"),
            ("__pycache__/m.py", "z = 1\n"),
            ("Cargo.toml", "[workspace]\n"),
            ("go/go.mod", "module fixture\n"),
            ("go/main.go", "package main\nfunc main() {}\n"),
            ("ignored/lib.rs", "fn ignored() {}\n"),
            ("aftignored/lib.rs", "fn aftignored() {}\n"),
            (".gitignore", "ignored/\n"),
            (".aftignore", "aftignored/\n"),
            (".DS_Store", ""),
            ("docs/readme.md", "# docs\n"),
            ("notes.txt", "notes\n"),
            ("data.db", "not a database\n"),
            ("deep/a/b/c.py", "w = 1\n"),
            ("storage/pkg/package.json", "{}"),
            ("storage/pkg/internal.ts", "export const internal = 1;\n"),
            ("storage/pkg/tool.config.mts", "export default {};\n"),
            ("pkg/main.ts", "export const main = 1;\n"),
            ("pkg/button.stories.tsx", "export const Story = {};\n"),
            ("pkg/bin/launch.sh", "#!/bin/sh\n"),
            ("pkg/dist/tool.config.ts", "export default {};\n"),
            ("ignored/tool.config.ts", "export default {};\n"),
        ] {
            write(&root, path, contents);
        }
        // Past the store's read limit: listed, never read.
        write(&root, "src/huge.rs", &"// filler\n".repeat(500_000));
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/main.rs", root.join("link.rs")).unwrap();
        crate::project_content::register_storage_root(&root.join("storage"));

        let fixture = crate::inspect::test_support::CheckoutFixture::open(&root, false);
        let checkout = &fixture.checkout;
        let view = checkout.view().expect("the scan is published");
        let from_store =
            InspectInventory::from_checkout(&root, &view).expect("the view stands in for a walk");
        let walked = InspectInventory::collect(&root, || true);
        assert_eq!(from_store.sources, walked.sources);
        assert_eq!(from_store.manifests, walked.manifests);
        assert_eq!(
            from_store.implicit_entry_points,
            walked.implicit_entry_points
        );
        let implicit = walked.implicit_entry_points.as_ref().unwrap();
        for kept in [
            "storage/pkg/tool.config.mts",
            "pkg/main.ts",
            "pkg/button.stories.tsx",
            "pkg/bin/launch.sh",
        ] {
            assert!(implicit.contains(&root.join(kept)), "{kept}");
        }
        for ignored in ["pkg/dist/tool.config.ts", "ignored/tool.config.ts"] {
            assert!(!implicit.contains(&root.join(ignored)), "{ignored}");
        }
        // The fixture exercises both sides of each rule.
        for kept in [
            "src/main.rs",
            "src/huge.rs",
            "pkg/lib.ts",
            "go/main.go",
            "deep/a/b/c.py",
        ] {
            assert!(walked.sources.contains(&root.join(kept)), "{kept}");
        }
        for left_out in [
            "src/.hidden.rs",
            "pkg/dist/out.js",
            "build/gen.rs",
            "node_modules/dep/index.js",
            "ignored/lib.rs",
            "aftignored/lib.rs",
            "storage/pkg/internal.ts",
            "link.rs",
        ] {
            assert!(!walked.sources.contains(&root.join(left_out)), "{left_out}");
        }
        assert!(walked
            .manifests
            .contains(&root.join("storage/pkg/package.json")));
        assert!(!walked
            .manifests
            .contains(&root.join("pkg/dist/package.json")));

        // A file added after the publication is listed once recorded.
        write(&root, "src/added.rs", "fn added() {}\n");
        checkout.note_paths(&[root.join("src/added.rs")]);
        let view = checkout.view().expect("a view after the change");
        let from_store = InspectInventory::from_checkout(&root, &view).unwrap();
        let walked = InspectInventory::collect(&root, || true);
        assert!(walked.sources.contains(&root.join("src/added.rs")));
        assert_eq!(from_store.sources, walked.sources);
    }

    #[test]
    fn published_inventory_refreshes_implicit_entry_points_after_file_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(temp.path());
        write(&root, "src/index.ts", "export const value = 1;\n");
        let fixture = crate::inspect::test_support::CheckoutFixture::open(&root, false);
        let checkout = &fixture.checkout;
        let resolve = || {
            let view = checkout.view().expect("published view");
            let inventory = Arc::new(InspectInventory::from_checkout(&root, &view).unwrap());
            let _guard = inventory.install();
            entry_points::resolve_entry_points(&root)
        };
        let path = root.join("src/tool.config.ts");
        let before = resolve();
        assert!(before.is_public_api_file(&root.join("src/index.ts")));
        assert!(!before.is_liveness_root_file(&path));

        write(&root, "src/tool.config.ts", "export default {};\n");
        checkout.note_paths(std::slice::from_ref(&path));
        let after = resolve();
        assert!(after.is_liveness_root_file(&path));
        assert_eq!(
            after.executable_root_exports()[&path],
            std::collections::BTreeSet::from(["default".to_owned()]),
        );

        std::fs::remove_file(&path).unwrap();
        checkout.note_paths(std::slice::from_ref(&path));
        assert!(!resolve().is_liveness_root_file(&path));
    }

    /// The same comparison on a real checkout named by
    /// `AFT_INVENTORY_PARITY_ROOT`, printing what differs. Run by hand on
    /// repositories before trusting the store's list in a new kind of
    /// checkout.
    #[test]
    #[ignore = "reads a real checkout named by AFT_INVENTORY_PARITY_ROOT"]
    fn inventory_from_the_index_store_matches_the_walk_on_a_real_checkout() {
        let root = canonicalize_normalized(Path::new(
            &std::env::var("AFT_INVENTORY_PARITY_ROOT").expect("AFT_INVENTORY_PARITY_ROOT"),
        ));
        let fixture = crate::inspect::test_support::CheckoutFixture::open(&root, false);
        let view = fixture.checkout.view().unwrap();
        let started = std::time::Instant::now();
        let from_store = InspectInventory::from_checkout(&root, &view).expect("stands in");
        let store_time = started.elapsed();
        let started = std::time::Instant::now();
        let walked = InspectInventory::collect(&root, || true);
        let walk_time = started.elapsed();
        let only = |left: &[PathBuf], right: &[PathBuf]| {
            left.iter()
                .filter(|path| right.binary_search(path).is_err())
                .cloned()
                .collect::<Vec<_>>()
        };
        println!(
            "{}: sources {} / {}, manifests {} / {}; store {store_time:?}, walk {walk_time:?}",
            root.display(),
            from_store.sources.len(),
            walked.sources.len(),
            from_store.manifests.len(),
            walked.manifests.len(),
        );
        println!(
            "sources only in the store: {:?}",
            only(&from_store.sources, &walked.sources)
        );
        println!(
            "sources only in the walk: {:?}",
            only(&walked.sources, &from_store.sources)
        );
        println!(
            "manifests only in the store: {:?}",
            only(&from_store.manifests, &walked.manifests)
        );
        println!(
            "manifests only in the walk: {:?}",
            only(&walked.manifests, &from_store.manifests)
        );
        assert_eq!(from_store.sources, walked.sources);
        assert_eq!(from_store.manifests, walked.manifests);
    }

    #[test]
    fn inspect_inventory_manifest_hash_rereads_contents_and_discovers_additions_and_removals() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(temp.path());
        let storage = tempfile::tempdir().unwrap();
        write(&root, "pkg/package.json", "{\"main\":\"one.js\"}");
        let cache =
            crate::inspect::InspectCache::open(storage.path().to_path_buf(), root.clone()).unwrap();
        let category = crate::inspect_category::InspectCategory::Duplicates;
        let original = cache.contribution_set_hash(category).unwrap();
        let inventory = Arc::new(InspectInventory::collect(&root, || true));
        let guard = inventory.install();
        assert_eq!(cache.contribution_set_hash(category).unwrap(), original);
        let path = root.join("pkg/package.json");
        let mtime =
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(&path).unwrap());
        write(&root, "pkg/package.json", "{\"main\":\"two.js\"}");
        filetime::set_file_mtime(&path, mtime).unwrap();
        let changed = cache.contribution_set_hash(category).unwrap();
        assert_ne!(
            changed, original,
            "manifest content is not memoized by metadata"
        );
        drop(guard);
        assert_eq!(cache.contribution_set_hash(category).unwrap(), changed);
        for (name, contents) in [
            ("new/Cargo.toml", "[workspace]\n"),
            ("other/package.json", "{}"),
            ("go/go.mod", "module example\n"),
        ] {
            let before = cache.contribution_set_hash(category).unwrap();
            write(&root, name, contents);
            let expected = cache.contribution_set_hash(category).unwrap();
            assert_ne!(before, expected, "adding {name} changes the hash");
            let inventory = Arc::new(InspectInventory::collect(&root, || true));
            let guard = inventory.install();
            assert_eq!(cache.contribution_set_hash(category).unwrap(), expected);
            drop(guard);
            std::fs::remove_file(root.join(name)).unwrap();
            let inventory = Arc::new(InspectInventory::collect(&root, || true));
            let _guard = inventory.install();
            assert_eq!(cache.contribution_set_hash(category).unwrap(), before);
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<InspectInventory>>> = const { RefCell::new(None) };
}

#[doc(hidden)]
pub fn current(root: &Path) -> Option<Arc<InspectInventory>> {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|inventory| inventory.matches(root))
            .cloned()
    })
}

pub(super) fn inherited() -> Option<Arc<InspectInventory>> {
    CURRENT.with(|slot| slot.borrow().clone())
}

/// The whole-project source list a background job needs, built before the
/// job is admitted: without a bound index store it walks the repository, and
/// admission holds the root lifecycle lock that unbinding the root waits for.
/// Installed around the admission, it lets the job's enqueue filter this list
/// instead of walking under the lock. It carries no manifests; install it
/// only around that enqueue.
#[doc(hidden)]
pub fn for_background_job(root: &Path) -> Arc<InspectInventory> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(hook) = BACKGROUND_JOB_LISTING_HOOK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    let scope = super::JobScope::for_project(root.to_path_buf());
    Arc::new(InspectInventory {
        root: canonicalize_normalized(root),
        sources: super::manager::scope_files(root, &scope),
        manifests: Vec::new(),
        implicit_entry_points: None,
        stamps: HashMap::new(),
    })
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Runs once on this thread while [`for_background_job`] lists files.
    #[doc(hidden)]
    pub static BACKGROUND_JOB_LISTING_HOOK: RefCell<Option<Box<dyn FnOnce()>>> =
        const { RefCell::new(None) };
}

/// The longest the first census waits for a sibling-seeded checkout.
const SIBLING_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(test)]
thread_local! {
    /// Replaces [`SIBLING_WAIT_CAP`] on this thread, so a test can wait out a
    /// sibling build on a slow runner without changing the production cap.
    static SIBLING_WAIT_CAP_FOR_TEST: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn sibling_wait_cap() -> std::time::Duration {
    #[cfg(test)]
    if let Some(cap) = SIBLING_WAIT_CAP_FOR_TEST.with(std::cell::Cell::get) {
        return cap;
    }
    SIBLING_WAIT_CAP
}

#[doc(hidden)]
pub struct InventoryGuard(Option<Arc<InspectInventory>>);

impl Drop for InventoryGuard {
    fn drop(&mut self) {
        CURRENT.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

impl InspectInventory {
    /// The first census can wait briefly for a sibling-seeded checkout. A
    /// published but unusable view, or a root whose walk differs from the
    /// store's scan, goes straight to the walk.
    #[doc(hidden)]
    pub fn from_bound_checkout(
        root: &Path,
        checkout: &crate::data_layer::runtime::DataCheckout,
        wait_until: Option<std::time::Instant>,
        cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
        use std::time::{Duration, Instant};

        let reader = checkout.checkout();
        let mut generation = reader.readiness_generation();
        if let Some(view) = checkout.view() {
            return Self::from_checkout(root, &view);
        }
        let deadline = wait_until?.min(Instant::now() + sibling_wait_cap());
        if canonicalize_normalized(root) != canonicalize_normalized(checkout.root())
            || walks_use_other_ignore_settings(root)
            || !checkout.may_publish_seeded_view()
        {
            return checkout
                .view()
                .and_then(|view| Self::from_checkout(root, &view));
        }
        let _waiting = reader.demand_index_build();
        loop {
            if cancelled() || Instant::now() >= deadline {
                return None;
            }
            if let Some(view) = checkout.view() {
                return Self::from_checkout(root, &view);
            }
            if !checkout.first_text_building() {
                return checkout
                    .view()
                    .and_then(|view| Self::from_checkout(root, &view));
            }
            // Cancellation is not signaled on the checkout's condition variable.
            reader.wait_for_readiness_change(
                &mut generation,
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25)),
            );
        }
    }

    #[doc(hidden)]
    pub fn install(self: &Arc<Self>) -> InventoryGuard {
        InventoryGuard(CURRENT.with(|slot| slot.replace(Some(Arc::clone(self)))))
    }

    /// Keeps the file states an opening census read, for the checks of that
    /// request. Its closing census must cover the same files.
    #[doc(hidden)]
    pub fn record_census(&mut self, files: &[(PathBuf, SourceStamp)]) {
        self.stamps = files.iter().cloned().collect();
    }

    pub(super) fn has_census(&self) -> bool {
        !self.stamps.is_empty()
    }

    pub(super) fn stamp(&self, path: &Path) -> Option<&SourceStamp> {
        self.stamps.get(path)
    }

    /// Whether both censuses found the same files in the same states.
    pub(super) fn same_census(&self, other: &Self) -> bool {
        std::ptr::eq(self, other) || self.stamps == other.stamps
    }

    pub(super) fn matches(&self, root: &Path) -> bool {
        self.root == root || self.root == canonicalize_normalized(root)
    }

    /// The inventory of `root` as its index-store checkout lists it in
    /// `view`, without walking the folder: the same sources and manifests
    /// [`collect`](Self::collect) finds, since the store's scan applies the
    /// same ignore files, skipped folders and nested-worktree boundary, and
    /// the rules the two walks add on top (hidden paths, the walks' skipped
    /// folder names, source languages, manifest names, AFT's own files) are
    /// applied here to each member's path.
    ///
    /// `None` when the view cannot stand in for a walk: it is of another
    /// folder, a rescan against the disk is still pending, or the root is one
    /// where the source walk uses other ignore settings (confinement, or a
    /// Jujutsu-only repository).
    #[doc(hidden)]
    pub fn from_checkout(
        root: &Path,
        view: &crate::data_layer::checkout::CheckoutView,
    ) -> Option<Self> {
        Self::from_view(root, view).ok()
    }

    /// [`from_checkout`](Self::from_checkout), saying why the view cannot
    /// stand in for a walk when it cannot.
    pub(crate) fn from_view(
        root: &Path,
        view: &crate::data_layer::checkout::CheckoutView,
    ) -> Result<Self, StoreListMiss> {
        if view.rescanning() {
            return Err(StoreListMiss::Rescanning);
        }
        Self::from_new_view(root, view)
    }

    /// [`from_view`](Self::from_view), for a view whose files were scanned
    /// only just now: a rescan that is still pending does not matter then,
    /// because a walk made at the same moment would miss the same changes.
    pub(crate) fn from_new_view(
        root: &Path,
        view: &crate::data_layer::checkout::CheckoutView,
    ) -> Result<Self, StoreListMiss> {
        let normalized_root = canonicalize_normalized(root);
        if canonicalize_normalized(view.root()) != normalized_root {
            return Err(StoreListMiss::OtherRoot);
        }
        if walks_use_other_ignore_settings(root) {
            return Err(StoreListMiss::OtherIgnoreSettings);
        }
        let mut sources = Vec::new();
        let mut manifests = Vec::new();
        let mut implicit_entry_points = Vec::new();
        for record in view.current_state().paths() {
            if record.kind == aft_store::checkout::PathKind::Symlink {
                continue;
            }
            let components: Vec<&[u8]> = record.path.split(|&byte| byte == b'/').collect();
            if components
                .iter()
                .any(|component| component.is_empty() || component.starts_with(b"."))
            {
                continue;
            }
            let relative = String::from_utf8_lossy(&record.path);
            if crate::callgraph::walk_could_include(&relative) {
                if let Some(path) = member_path(root, &components) {
                    if !crate::project_content::is_excluded_file_by_path(&path) {
                        sources.push(path);
                    }
                }
            }
            let (name, directories) = components.split_last().expect("a member has a name");
            let manifest_name = matches!(*name, b"Cargo.toml" | b"package.json" | b"go.mod");
            let implicit_name =
                entry_points::is_implicit_entry_point(Path::new(""), Path::new(relative.as_ref()));
            if (manifest_name || implicit_name)
                && !directories.iter().any(|directory| {
                    entry_points::should_skip_manifest_dir(Path::new(
                        String::from_utf8_lossy(directory).as_ref(),
                    ))
                })
            {
                if let Some(path) = member_path(&normalized_root, &components) {
                    // The lossy path above is only a prefilter; a non-UTF-8
                    // filename may not match the entry-point rule on disk.
                    if implicit_name
                        && entry_points::is_implicit_entry_point(&normalized_root, &path)
                    {
                        implicit_entry_points.push(path.clone());
                    }
                    if manifest_name {
                        manifests.push(path);
                    }
                }
            }
        }
        sources.sort();
        manifests.sort();
        manifests.dedup();
        implicit_entry_points.sort();
        Ok(Self {
            root: normalized_root,
            sources,
            manifests,
            implicit_entry_points: Some(implicit_entry_points),
            stamps: HashMap::new(),
        })
    }

    #[doc(hidden)]
    pub fn collect(root: &Path, keep_walking: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        let _profile = super::walk_profile::Walk::start("shared_inventory");
        let normalized_root = canonicalize_normalized(root);
        let budget = Arc::new(keep_walking);
        let lists = if walks_use_other_ignore_settings(root) {
            let walk_budget = Arc::clone(&budget);
            let sources = crate::callgraph::walk_project_files_while(
                root,
                if crate::data_layer::read_fence::active() {
                    crate::project_walk::IgnoreFileAccess::Fenced
                } else {
                    crate::project_walk::IgnoreFileAccess::Allowed
                },
                move || walk_budget(),
            )
            .collect();
            let entry_budget = Arc::clone(&budget);
            let entries = entry_points::uncached_entry_point_files_while(
                &normalized_root,
                move || entry_budget(),
                |path| {
                    entry_points::is_entry_point_manifest(path)
                        || entry_points::is_implicit_entry_point(&normalized_root, path)
                },
            );
            (
                sources,
                entries
                    .iter()
                    .filter(|path| entry_points::is_entry_point_manifest(path))
                    .cloned()
                    .collect(),
                entries
                    .into_iter()
                    .filter(|path| entry_points::is_implicit_entry_point(&normalized_root, path))
                    .collect(),
            )
        } else {
            #[derive(Default)]
            struct Census {
                // Some directories belong to just one walk. Their descendants
                // inherit each policy's decision even when the union descends.
                directories: HashMap<PathBuf, (bool, bool)>,
                sources: Vec<PathBuf>,
                // Keep only the candidates needed for entry-point resolution
                // and hashing, rather than sorting the entire file list.
                manifests: Vec<PathBuf>,
                implicit_entry_points: Vec<PathBuf>,
            }
            let census = Arc::new(Mutex::new(Census::default()));
            let collected = Arc::clone(&census);
            let filter_budget = Arc::clone(&budget);
            let walk_root = root.to_path_buf();
            let entry_root = normalized_root.clone();
            let worktrees = crate::project_content::NestedWorktreeBoundary::for_root(root);
            let mut builder = entry_points::manifest_walk_builder(root);
            builder.filter_entry(move |entry| {
                #[cfg(any(test, feature = "test-support"))]
                super::walk_profile::entry();
                if !filter_budget() {
                    return false;
                }
                #[cfg(any(test, feature = "test-support"))]
                crate::callgraph::PROJECT_WALK_ENTRIES.with(|count| count.set(count.get() + 1));
                let mut state = collected.lock().unwrap();
                let (source_parent, manifest_parent) = entry
                    .path()
                    .parent()
                    .and_then(|parent| state.directories.get(parent))
                    .copied()
                    .unwrap_or((true, true));
                let source = source_parent
                    && crate::callgraph::project_walk_entry_is_included(entry, &worktrees);
                // A source-admitted directory already passed the shared worktree
                // boundary check; manifest-only directories still need that check.
                let manifest = manifest_parent
                    && !crate::project_walk::has_linked_ignore_file(entry)
                    && (!entry.file_type().is_some_and(|kind| kind.is_dir())
                        || (!entry_points::should_skip_manifest_dir(entry.path())
                            && (source
                                || !crate::search_index::is_nested_worktree_entry(
                                    entry, &worktrees,
                                ))));
                if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    state
                        .directories
                        .insert(entry.path().to_path_buf(), (source, manifest));
                } else if entry.file_type().is_some_and(|kind| kind.is_file()) {
                    if source
                        && crate::parser::detect_language_any(
                            entry.path(),
                            cfg!(feature = "wasm-grammars"),
                        )
                        .is_some()
                    {
                        state.sources.push(entry.path().to_path_buf());
                    }
                    if manifest {
                        let is_manifest = entry_points::is_entry_point_manifest(entry.path());
                        let is_implicit =
                            entry_points::is_implicit_entry_point(&walk_root, entry.path());
                        if is_manifest || is_implicit {
                            let relative = entry
                                .path()
                                .strip_prefix(&walk_root)
                                .expect("walk entry under root");
                            let path = entry_root.join(relative);
                            if is_implicit {
                                state.implicit_entry_points.push(path.clone());
                            }
                            if is_manifest {
                                state.manifests.push(path);
                            }
                        }
                    }
                }
                source || manifest
            });
            let mut walker = builder.build();
            while budget() && walker.next().is_some() {
                crate::tool_progress::report();
            }
            drop(walker);
            let mut state = census.lock().unwrap();
            (
                std::mem::take(&mut state.sources),
                std::mem::take(&mut state.manifests),
                std::mem::take(&mut state.implicit_entry_points),
            )
        };
        let (mut sources, mut manifests, mut implicit_entry_points) = lists;
        sources.sort();
        manifests.sort();
        manifests.dedup();
        implicit_entry_points.sort();
        Self {
            root: normalized_root,
            sources,
            manifests,
            implicit_entry_points: Some(implicit_entry_points),
            stamps: HashMap::new(),
        }
    }
}

/// Why the index store's list of a folder's files could not stand in for a
/// walk of the folder, so the caller walked it instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum StoreListMiss {
    /// No index-store checkout of the folder is bound in this process.
    NotBound,
    /// The folder holds repositories, each with a checkout of its own, and
    /// has none itself.
    FolderOfRepositories,
    /// The index store never binds the folder (home folder, drive root, or
    /// every index off).
    Withheld,
    /// The checkout is bound but has not published its first scan.
    NotPublished,
    /// A rescan against the disk is pending, so the list can miss changes.
    Rescanning,
    /// The checkout is of another folder.
    OtherRoot,
    /// The source walk uses ignore settings the store's scan does not
    /// (confinement, or a Jujutsu-only repository).
    OtherIgnoreSettings,
}

impl StoreListMiss {
    /// The name logs give this reason.
    #[doc(hidden)]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotBound => "not_bound",
            Self::FolderOfRepositories => "folder_of_repositories",
            Self::Withheld => "withheld",
            Self::NotPublished => "not_published",
            Self::Rescanning => "rescanning",
            Self::OtherRoot => "other_root",
            Self::OtherIgnoreSettings => "other_ignore_settings",
        }
    }
}

/// Whether the source walk at `root` uses ignore settings the shared walk
/// (and the index store's scan) does not: under confinement, and in a
/// Jujutsu-only repository. There the two walks run separately rather than
/// broadening either set.
fn walks_use_other_ignore_settings(root: &Path) -> bool {
    aft_db::read_fence::active()
        || (root.ancestors().any(|path| path.join(".jj").exists())
            && !root.ancestors().any(|path| path.join(".git").exists()))
}

/// `base` joined with a member's `/`-separated path components, spelled with
/// this system's separator as a walk would spell it. `None` for a component
/// that is not valid UTF-8 on a system whose paths must be.
fn member_path(base: &Path, components: &[&[u8]]) -> Option<PathBuf> {
    let mut path = base.to_path_buf();
    for component in components {
        #[cfg(unix)]
        path.push(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(component));
        #[cfg(not(unix))]
        path.push(std::str::from_utf8(component).ok()?);
    }
    Some(path)
}
