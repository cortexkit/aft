//! aft_inspect's dead-code analysis, read from the data layer.
//!
//! Dead code analyses a snapshot of the call graph: every file, exported
//! symbol, outbound call and entry point (`CallgraphSnapshot`). It comes
//! from the root's checkout once its call graph is published with no
//! changes pending; until then dead code reports the call graph as
//! building, so a change not resolved yet is never answered from an older
//! publication.
//!
//! Unused exports and the Tier-1 categories do not read the call graph.
//! Cached results are keyed by the files they were computed from.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

#[cfg(test)]
pub(crate) use crate::data_layer::bound_checkouts::note_root;
pub(crate) use crate::data_layer::bound_checkouts::RootKind;
use crate::data_layer::bound_checkouts::{
    bind_changes, bound_checkout_roots, newest_bound_checkouts, root_kind, wait_for_bind_change,
};
use crate::data_layer::runtime::DataCheckout;
use crate::inspect::job::{canonicalize_normalized, normalize_path, CallgraphSnapshot};
/// How long a dead-code run waits for recorded edits to reach the call
/// graph, as the call-graph commands do.
const SNAPSHOT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    /// A shorter [`SNAPSHOT_WAIT`] for a test whose call graph can't finish.
    pub(crate) static SNAPSHOT_WAIT_FOR_TEST: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

fn snapshot_wait() -> std::time::Duration {
    #[cfg(test)]
    if let Some(wait) = SNAPSHOT_WAIT_FOR_TEST.get() {
        return wait;
    }
    SNAPSHOT_WAIT
}

/// What [`DeadCodeSources::snapshot`] found for a root.
pub(crate) enum DeadCodeSnapshot {
    Ready(Arc<CallgraphSnapshot>),
    /// No checkout is bound for the root yet, or its call graph is building
    /// or catching up with edits.
    Building,
    /// The call graph failed to build, refresh or read.
    Failed(String),
}

/// The data-layer checkouts dead code reads, by the project root inspect
/// analyses. Holds each checkout weakly: the request context owns it, and a root bound to another
/// checkout drops the old one.
#[derive(Default)]
pub(crate) struct DeadCodeSources {
    checkouts: Mutex<HashMap<PathBuf, Weak<DataCheckout>>>,
}

impl DeadCodeSources {
    /// Lets dead code at `project_root` read its snapshot from `checkout`.
    /// A checkout of another folder is not used: its call graph would
    /// describe different files.
    pub(crate) fn bind(&self, project_root: &Path, checkout: &Arc<DataCheckout>) {
        if canonicalize_normalized(checkout.root()) != normalize_path(project_root) {
            crate::slog_info!(
                "tier2 dead_code: data layer not used for {}: its checkout is of {}",
                project_root.display(),
                checkout.root().display()
            );
            return;
        }
        self.checkouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(normalize_path(project_root), Arc::downgrade(checkout));
    }

    /// The checkout bound for `project_root`. Keys are normalized, so a root
    /// spelled with the Windows verbatim prefix (`\\?\C:\...`, what
    /// `std::fs::canonicalize` returns there) finds the same checkout as
    /// its plain spelling.
    fn checkout(&self, project_root: &Path) -> Option<Arc<DataCheckout>> {
        self.checkouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&normalize_path(project_root))
            .and_then(Weak::upgrade)
    }

    pub(crate) fn inspect_facts(&self, root: &Path) -> Option<aft_store::family::InspectFacts> {
        if aft_db::read_fence::active() {
            return None;
        }
        Some(self.checkout(root)?.checkout().inspect_facts())
    }

    /// The inventory of `project_root` from its bound checkout's current
    /// view, when the view can stand in for a walk of the folder (see
    /// [`InspectInventory::from_checkout`]); `None` sends the caller to the
    /// walk.
    pub(crate) fn inventory(
        &self,
        project_root: &Path,
    ) -> Option<crate::inspect::inventory::InspectInventory> {
        let checkout = self.checkout(project_root)?;
        let view = checkout.view()?;
        crate::inspect::inventory::InspectInventory::from_checkout(project_root, &view)
    }

    /// Whether `project_root` has no call graph to analyse yet: no checkout
    /// is bound for it, or its first call graph is not published. Checked
    /// without waiting, before a run opens the inspect cache and before a
    /// cached result is served, so neither a run nor a cached answer stands
    /// in for a graph that doesn't exist yet. A published graph with edits
    /// pending is not busy: [`Self::snapshot`] brings it up to date.
    pub(crate) fn callgraph_busy(&self, project_root: &Path) -> bool {
        self.checkout(project_root)
            .and_then(|checkout| checkout.view())
            .is_none_or(|view| !view.status().callgraph_published)
    }

    /// Waits up to [`SNAPSHOT_WAIT`] for `project_root`'s first call graph to
    /// be published, asking for its build first, as an exact reader waits for
    /// pending edits. Returns whether the root still has no graph: no checkout
    /// is bound, the wait ran out, or the build failed.
    pub(crate) fn wait_for_first_callgraph(&self, project_root: &Path) -> bool {
        let Some(checkout) = self.checkout(project_root) else {
            return true;
        };
        match checkout.fresh_view_in_turn(snapshot_wait()) {
            crate::data_layer::runtime::Fresh::Ready(_) => false,
            crate::data_layer::runtime::Fresh::Building
            | crate::data_layer::runtime::Fresh::Failed(_) => self.callgraph_busy(project_root),
        }
    }

    /// Drops the dead-code snapshot every bound checkout's current view keeps
    /// between requests; the next request builds it again. Returns how many
    /// were held.
    pub(crate) fn release_dead_code_snapshots(&self) -> usize {
        let checkouts = self
            .checkouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        checkouts
            .iter()
            .filter_map(|checkout| checkout.view())
            .filter(|view| view.release_dead_code_snapshot())
            .count()
    }

    /// The dead-code snapshot of `project_root` from its checkout's view,
    /// once the view is published and its call graph has no changes
    /// pending.
    pub(crate) fn snapshot(&self, project_root: &Path) -> DeadCodeSnapshot {
        let Some(checkout) = self.checkout(project_root) else {
            return DeadCodeSnapshot::Building;
        };
        // The call graph is refreshed lazily, so ask for the edits recorded
        // since the last refresh to be resolved, as any exact reader does.
        let view = match checkout.fresh_view_in_turn(snapshot_wait()) {
            crate::data_layer::runtime::Fresh::Ready(view) => view,
            crate::data_layer::runtime::Fresh::Building => {
                let state = checkout.view().map_or_else(
                    || "nothing published yet".to_string(),
                    |view| format!("call graph {:?}", view.status().callgraph),
                );
                crate::slog_info!(
                    "tier2 dead_code: data layer still building for {}: {state}",
                    project_root.display()
                );
                return DeadCodeSnapshot::Building;
            }
            crate::data_layer::runtime::Fresh::Failed(reason) => {
                crate::slog_warn!(
                    "tier2 dead_code: data layer call graph failed for {}: {reason}",
                    project_root.display()
                );
                return DeadCodeSnapshot::Failed(reason.error);
            }
        };
        let started = Instant::now();
        // Each publication's dead-code graph is kept beside the family's
        // store, so later rollups over the same publication read it.
        let section_dir = checkout.checkout().family_dir().join("dead-code");
        match view.dead_code_snapshot_in(Some(section_dir), &super::InspectEntryPoints) {
            Ok(snapshot) => {
                crate::slog_info!(
                    "perf tier2_callgraph_snapshot: source=data_layer files={} entry_points={} ms={}",
                    snapshot.files.len(),
                    snapshot.entry_points.len(),
                    started.elapsed().as_millis()
                );
                DeadCodeSnapshot::Ready(snapshot)
            }
            Err(error) => {
                crate::slog_warn!(
                    "tier2 dead_code: data layer snapshot failed for {}: {error}",
                    project_root.display()
                );
                DeadCodeSnapshot::Failed(error.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::scanners::todos::{FileTodos, StoredTodos};

    #[test]
    fn todo_store_preserves_scope_order_skips_and_unavailable_roots() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(temp.path());
        std::fs::write(root.join("first.rs"), "// TODO: first\n").unwrap();
        std::fs::write(root.join("second.rs"), "// FIXME: second\n").unwrap();
        std::fs::write(root.join("data.json"), "{\"x\": \"TODO\"}").unwrap();
        std::fs::write(root.join("binary.rs"), b"// TODO: not text\0").unwrap();
        let config = crate::config::Config::default();
        assert!(matches!(
            stored_todos_now(&root, &config, &[]).unwrap(),
            (StoredTodos::Pending, false)
        ));
        let _ctx = bind_published_for_test(&root);
        let scope = ["second.rs", "data.json", "first.rs", "binary.rs"].map(|path| root.join(path));
        let (StoredTodos::Files { files, .. }, false) =
            stored_todos_now(&root, &config, &scope).unwrap()
        else {
            panic!("store must be readable");
        };
        assert!(
            matches!(&files[0], FileTodos::Counted { counts, items } if counts.total == 1 && items[0].marker == "FIXME")
        );
        assert!(matches!(&files[1], FileTodos::NotScanned));
        assert!(
            matches!(&files[2], FileTodos::Counted { counts, items } if counts.total == 1 && items[0].marker == "TODO")
        );
        assert!(matches!(&files[3], FileTodos::NotScanned));
        let withheld = root.join("withheld");
        std::fs::create_dir(&withheld).unwrap();
        note_root(&withheld, RootKind::Withheld);
        assert!(matches!(
            stored_todos_now(&withheld, &config, &[]).unwrap(),
            (StoredTodos::Unavailable(TODOS_NO_INDEX_STORE), false)
        ));
    }

    #[test]
    fn todo_store_retries_a_worker_edit_that_changed_before_the_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(temp.path());
        let file = root.join("worker.rs");
        std::fs::write(&file, "// TODO: original\n").unwrap();
        let fixture = bind_published_for_test(&root);
        fixture.checkout.set_background_refresh(false);
        std::fs::write(&file, "// TODO: first edit\n").unwrap();
        fixture
            .checkout
            .checkout()
            .record_paths(&[b"worker.rs".to_vec()])
            .unwrap();
        std::fs::write(&file, "// FIXME: second edit\n").unwrap();

        let config = crate::config::Config::default();
        let (StoredTodos::Files { files, .. }, false) =
            stored_todos_now(&root, &config, &[file]).unwrap()
        else {
            panic!("the count should retry from the newly recorded file");
        };
        assert!(matches!(&files[0], FileTodos::Counted { counts, items }
            if counts.total == 1 && items.len() == 1 && items[0].marker == "FIXME"));
    }
}

// Agent-visible reasons for the TODO count, approved by Ufuk; change them
// only with his approval.
/// Why a root whose checkout builds no call graph has no TODO count.
fn todos_call_graph_off() -> &'static str {
    if aft_base::tool_gate::reply_tool_available("grep") {
        "TODO counts are unavailable because the call-graph index is off. Use grep to look for TODOs."
    } else {
        "TODO counts are unavailable because the call-graph index is off."
    }
}
/// Why a root the index store never indexes has no TODO count.
pub(crate) const TODOS_NO_INDEX_STORE: &str =
    "this folder is not indexed (home folder, drive root, or all indexes off)";
/// Why a file the index store could not extract has no TODO markers.
pub(crate) const TODOS_NOT_PARSED: &str = "no TODO record for this file in the index store";
/// Why a file of a folder of repositories that is in none of them has no
/// TODO markers.
pub(crate) const TODOS_OUTSIDE_REPOSITORIES: &str = "not inside any repository in this folder";
/// Opens the reason of the gap naming the repositories of a folder of
/// repositories whose TODOs are not counted yet: they have no checkout.
pub(crate) const TODOS_REPOSITORIES_NOT_INDEXED: &str =
    "repositories in this folder not indexed yet";

fn bound_checkout(
    project_root: &Path,
) -> Result<Arc<DataCheckout>, crate::inspect::inventory::StoreListMiss> {
    use crate::inspect::inventory::StoreListMiss;
    let root = canonicalize_normalized(project_root);
    // Upgraded under the lock, compared after it: comparing resolves each
    // checkout's root on disk.
    let bound = newest_bound_checkouts();
    bound
        .into_iter()
        .find(|checkout| canonicalize_normalized(checkout.root()) == root)
        .ok_or_else(|| match root_kind(&root) {
            RootKind::Repositories => StoreListMiss::FolderOfRepositories,
            RootKind::Withheld => StoreListMiss::Withheld,
            RootKind::Own => StoreListMiss::NotBound,
        })
}

fn bound_view(
    project_root: &Path,
) -> Result<crate::data_layer::checkout::CheckoutView, crate::inspect::inventory::StoreListMiss> {
    bound_checkout(project_root)?
        .view()
        .ok_or(crate::inspect::inventory::StoreListMiss::NotPublished)
}

/// The applied generation of the checkout view [`bound_inventory`] reads.
/// Recording a watcher-delivered path advances it even though the watcher's
/// invalidating-event count does not change again.
#[doc(hidden)]
pub fn bound_inventory_generation(project_root: &Path) -> Option<String> {
    bound_view(project_root)
        .ok()
        .map(|view| view.text_generation())
}

/// The inventory of `project_root` from the newest checkout of that folder
/// this process has bound, when its view can stand in for a walk of the
/// folder (see [`InspectInventory::from_checkout`]); otherwise why it
/// cannot, and the caller walks. Unlike [`DeadCodeSources::inventory`] it
/// needs no `aft_inspect` request to have bound the checkout for dead code
/// first, so background work such as the status bar's TODO refresh lists
/// files from it too.
#[doc(hidden)]
pub fn bound_inventory(
    project_root: &Path,
) -> Result<crate::inspect::inventory::InspectInventory, crate::inspect::inventory::StoreListMiss> {
    use crate::inspect::inventory::InspectInventory;
    let view = bound_view(project_root)?;
    InspectInventory::from_view(project_root, &view)
}

/// [`bound_inventory`], for a thread that runs while the root is still being
/// opened: it waits until the root's checkout is bound and has published its
/// text index, whether or not its call graph is built. `wait` limits the time
/// in which the text index is not even being built. The wait ends early when
/// no list will come, because the indexes are off or have failed, and when
/// `wanted` says that nobody needs it any more.
#[doc(hidden)]
pub fn bound_inventory_within(
    project_root: &Path,
    wait: std::time::Duration,
    wanted: impl Fn() -> bool,
) -> Result<crate::inspect::inventory::InspectInventory, crate::inspect::inventory::StoreListMiss> {
    use crate::inspect::inventory::StoreListMiss;
    use std::time::Duration;
    // Publishing the text index is signalled. Nothing signals that a build was
    // queued or that the index has finished comparing its files with the disk,
    // so those are looked up this often.
    const SLICE: Duration = Duration::from_millis(100);
    const BUILDING_SLICE: Duration = Duration::from_secs(1);
    let mut deadline = Instant::now() + wait;
    // Nothing was published when this looked first, so whatever is published
    // later comes from a scan of the files made since.
    let mut unpublished = false;
    loop {
        let binds = bind_changes();
        let miss = match bound_inventory(project_root) {
            Ok(inventory) => return Ok(inventory),
            Err(miss) => miss,
        };
        let checkout = match miss {
            StoreListMiss::NotBound => None,
            StoreListMiss::NotPublished | StoreListMiss::Rescanning => {
                bound_checkout(project_root).ok()
            }
            _ => return Err(miss),
        };
        let Some(checkout) = checkout else {
            if !wanted()
                || Instant::now() >= deadline
                || crate::data_layer::runtime::bind_failed(&canonicalize_normalized(project_root))
            {
                return Err(miss);
            }
            wait_for_bind_change(binds, deadline, &wanted);
            continue;
        };
        let _waiting = checkout.checkout().demand_index_build();
        loop {
            let mut generation = checkout.checkout().readiness_generation();
            match checkout.view() {
                Some(view) if unpublished => {
                    return crate::inspect::inventory::InspectInventory::from_new_view(
                        project_root,
                        &view,
                    );
                }
                Some(view) if !view.rescanning() => break,
                Some(_) => {}
                None => unpublished = true,
            }
            let building = checkout.first_text_building();
            if building {
                deadline = Instant::now() + wait;
            }
            if checkout.last_failure().is_some() || !wanted() || Instant::now() >= deadline {
                return Err(miss);
            }
            let slice = if building { BUILDING_SLICE } else { SLICE };
            checkout.checkout().wait_for_readiness_change(
                &mut generation,
                slice.min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

/// How long the TODO count waits for a bound checkout that is building or
/// catching up before it reports itself pending, as dead code waits for its
/// call graph.
const TODO_STORE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The TODO markers of `scope_files` (absolute) of `project_root`, from the
/// records of the root's bound checkout, or, for a folder of repositories,
/// of the bound checkouts of the repositories in it. Nothing is parsed: a
/// file whose record is not there yet makes the whole count pending, after
/// waiting up to [`TODO_STORE_WAIT`] for a bound checkout to catch up. A
/// root with no checkout bound yet is pending at once.
///
/// # Errors
///
/// When a record cannot be read.
pub(crate) fn stored_todos(
    project_root: &Path,
    config: &crate::config::Config,
    scope_files: &[PathBuf],
) -> Result<crate::inspect::scanners::todos::StoredTodos, String> {
    use crate::inspect::scanners::todos::StoredTodos;
    let deadline = Instant::now() + todo_store_wait(project_root);
    loop {
        let (todos, building) = stored_todos_now(project_root, config, scope_files)?;
        if !matches!(todos, StoredTodos::Pending)
            || !building
            || Instant::now() >= deadline
            || crate::executor::current_job_cancelled()
        {
            return Ok(todos);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// [`TODO_STORE_WAIT`], or for a test the wait it set for `project_root`.
fn todo_store_wait(project_root: &Path) -> std::time::Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        let root = canonicalize_normalized(project_root);
        if let Some((_, wait)) = STORE_WAITS_FOR_TEST
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(held, _)| *held == root)
        {
            return *wait;
        }
    }
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = project_root;
    TODO_STORE_WAIT
}

#[cfg(any(test, feature = "test-support"))]
static STORE_WAITS_FOR_TEST: Mutex<Vec<(PathBuf, std::time::Duration)>> = Mutex::new(Vec::new());

/// Makes the TODO count of `project_root` wait `wait` for a building
/// checkout instead of [`TODO_STORE_WAIT`].
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn set_todo_store_wait_for_test(project_root: &Path, wait: std::time::Duration) {
    STORE_WAITS_FOR_TEST
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((canonicalize_normalized(project_root), wait));
}

/// [`stored_todos`] without waiting, and whether a bound checkout is still
/// building or catching up.
fn stored_todos_now(
    project_root: &Path,
    config: &crate::config::Config,
    scope_files: &[PathBuf],
) -> Result<(crate::inspect::scanners::todos::StoredTodos, bool), String> {
    stored_todos_read(project_root, config, scope_files, true)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn stored_todos_uncached_for_test(
    project_root: &Path,
    config: &crate::config::Config,
    scope_files: &[PathBuf],
) -> Result<crate::inspect::scanners::todos::StoredTodos, String> {
    stored_todos_read(project_root, config, scope_files, false).map(|(todos, _)| todos)
}

fn stored_todos_read(
    project_root: &Path,
    config: &crate::config::Config,
    scope_files: &[PathBuf],
    memoized: bool,
) -> Result<(crate::inspect::scanners::todos::StoredTodos, bool), String> {
    let mut changed = false;
    let first = stored_todos_attempt(project_root, config, scope_files, memoized, &mut changed)?;
    if !changed {
        return Ok(first);
    }
    // The failed digest check recorded the file again. Restart the whole
    // count once so its detail page and totals use the same views.
    changed = false;
    let (todos, building) =
        stored_todos_attempt(project_root, config, scope_files, memoized, &mut changed)?;
    Ok((todos, building && !changed))
}

fn stored_todos_attempt(
    project_root: &Path,
    config: &crate::config::Config,
    scope_files: &[PathBuf],
    memoized: bool,
    changed: &mut bool,
) -> Result<(crate::inspect::scanners::todos::StoredTodos, bool), String> {
    use crate::inspect::scanners::todos::{counted_file_todos, file_todos, FileTodos, StoredTodos};
    let root = canonicalize_normalized(project_root);
    let bound = bound_checkout_roots();
    // The root's own checkout, newest first; or, for a folder of
    // repositories, the checkouts of the repositories in it, and the
    // repositories that have none bound yet.
    let kind = root_kind(&root);
    let own = bound
        .iter()
        .rev()
        .find(|(checkout_root, _)| *checkout_root == root);
    let mut unindexed = Vec::new();
    let mut covering = match own {
        Some(own) => vec![own.clone()],
        None if kind == RootKind::Repositories => {
            let mut children = bound
                .iter()
                .filter(|(checkout_root, _)| {
                    checkout_root.starts_with(&root) && *checkout_root != root
                })
                .cloned()
                .collect::<Vec<_>>();
            // One checkout per child root, the newest bound.
            children.reverse();
            let mut seen = Vec::new();
            children.retain(|(checkout_root, _)| {
                let first = !seen.contains(checkout_root);
                seen.push(checkout_root.clone());
                first
            });
            if let Some(session) = crate::data_layer::parent_session::session_for_root(&root) {
                // Until the folder's repositories are found, which of them
                // lack a checkout is not known.
                if session.discovery().is_none() {
                    return Ok((StoredTodos::Pending, false));
                }
                for child in session.children() {
                    let child_root = canonicalize_normalized(&child.root);
                    if !seen.contains(&child_root) {
                        unindexed.push((
                            child_root,
                            child.relative.to_string_lossy().replace('\\', "/"),
                        ));
                    }
                }
            }
            children
        }
        None => Vec::new(),
    };
    let indexes = &config.indexes;
    if covering.is_empty() {
        let todos = match kind {
            RootKind::Withheld => StoredTodos::Unavailable(TODOS_NO_INDEX_STORE),
            RootKind::Own if !indexes.callgraph => StoredTodos::Unavailable(todos_call_graph_off()),
            // Not bound yet; a folder of repositories binds each one the
            // first time a query reaches it.
            RootKind::Own | RootKind::Repositories => StoredTodos::Pending,
        };
        return Ok((todos, false));
    }
    if covering
        .iter()
        .any(|(_, checkout)| !checkout.checkout().planes().callgraph)
    {
        return Ok((StoredTodos::Unavailable(todos_call_graph_off()), false));
    }
    // Longest root first, so a file goes to the deepest checkout holding it.
    covering.sort_by_key(|(checkout_root, _)| std::cmp::Reverse(checkout_root.as_os_str().len()));
    let mut files = (0..scope_files.len())
        .map(|_| None)
        .collect::<Vec<Option<FileTodos>>>();
    let mut held = vec![false; scope_files.len()];
    let mut views = Vec::new();
    // A repository with no checkout yet is named as a gap; its files are
    // neither counted nor listed one by one.
    for (position, file) in scope_files.iter().enumerate() {
        let file = normalize_path(file);
        if unindexed
            .iter()
            .any(|(child_root, _)| file.starts_with(child_root))
        {
            held[position] = true;
            files[position] = Some(FileTodos::NotScanned);
        }
    }
    for (checkout_root, checkout) in &covering {
        let Some(view) = checkout.view() else {
            return Ok((StoredTodos::Pending, true));
        };
        // Records come with the first call graph's build, and a rescan can find
        // changes the view does not have yet.
        if !view.status().records_published || view.rescanning() {
            return Ok((StoredTodos::Pending, true));
        }
        let mut positions = Vec::new();
        let mut paths = Vec::new();
        for (position, file) in scope_files.iter().enumerate() {
            if held[position] {
                continue;
            }
            let file = normalize_path(file);
            let Ok(relative) = file.strip_prefix(checkout_root) else {
                continue;
            };
            held[position] = true;
            let Some(relative) = relative.to_str() else {
                files[position] = Some(FileTodos::NotScanned);
                continue;
            };
            positions.push(position);
            paths.push(relative.replace('\\', "/").into_bytes());
        }
        if !memoized {
            let found = checkout
                .checkout()
                .todo_markers(
                    &view,
                    &paths,
                    crate::inspect::scanners::source_text::MAX_SOURCE_BYTES,
                )
                .map_err(|error| error.to_string())?;
            for (position, todos) in positions.into_iter().zip(found) {
                use crate::data_layer::checkout::PathTodos;
                let path = &scope_files[position];
                files[position] = Some(match todos {
                    _ if file_todos_skip(path) => FileTodos::NotScanned,
                    PathTodos::Changed => {
                        *changed = true;
                        return Ok((StoredTodos::Pending, true));
                    }
                    PathTodos::Missing => return Ok((StoredTodos::Pending, true)),
                    PathTodos::Absent | PathTodos::Unrecorded => FileTodos::NotScanned,
                    PathTodos::TooLarge => {
                        FileTodos::Skipped(crate::inspect::scanners::source_text::TOO_LARGE)
                    }
                    PathTodos::Unextracted | PathTodos::Recorded(None) => {
                        FileTodos::Skipped(TODOS_NOT_PARSED)
                    }
                    PathTodos::Recorded(Some(todos)) => {
                        file_todos(path, todos).unwrap_or(FileTodos::Skipped(TODOS_NOT_PARSED))
                    }
                });
            }
            continue;
        }
        let found = checkout
            .checkout()
            .todo_counts(
                &view,
                &paths,
                crate::inspect::scanners::source_text::MAX_SOURCE_BYTES,
            )
            .map_err(|error| error.to_string())?;
        for (position, todos) in positions.into_iter().zip(found) {
            use crate::data_layer::checkout::PathTodoCounts;
            let path = &scope_files[position];
            files[position] = Some(match todos {
                // Plain JSON is never read, whatever the store holds.
                _ if file_todos_skip(path) => FileTodos::NotScanned,
                PathTodoCounts::Changed => {
                    *changed = true;
                    return Ok((StoredTodos::Pending, true));
                }
                PathTodoCounts::Missing => return Ok((StoredTodos::Pending, true)),
                PathTodoCounts::Absent | PathTodoCounts::Unrecorded => FileTodos::NotScanned,
                PathTodoCounts::TooLarge => {
                    FileTodos::Skipped(crate::inspect::scanners::source_text::TOO_LARGE)
                }
                PathTodoCounts::Unextracted | PathTodoCounts::Recorded(None) => {
                    FileTodos::Skipped(TODOS_NOT_PARSED)
                }
                PathTodoCounts::Recorded(Some(todos)) => {
                    counted_file_todos(path, todos).unwrap_or(FileTodos::Skipped(TODOS_NOT_PARSED))
                }
            });
        }
        views.push((checkout_root, checkout, view));
    }
    // The count memo retains no text. Read only records contributing to the
    // existing detail page, choosing them in scope order even when the scope
    // spans repositories. Test-tree markers never contribute to that page.
    let mut remaining = crate::inspect::scanners::todos::MAX_ITEMS;
    let mut details = Vec::new();
    for (position, file) in scope_files.iter().enumerate() {
        let Some(FileTodos::Counted { counts, .. }) = &files[position] else {
            continue;
        };
        let relative = file
            .strip_prefix(project_root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        if remaining == 0 || counts.total == 0 || crate::inspect::job::is_test_tree_file(&relative)
        {
            continue;
        }
        remaining = remaining.saturating_sub(counts.total);
        details.push(position);
    }
    for (checkout_root, checkout, view) in &views {
        let mut positions = Vec::new();
        let mut paths = Vec::new();
        for &position in &details {
            let path = normalize_path(&scope_files[position]);
            // Match the same deepest checkout used for the count.
            let owner = covering.iter().find(|(root, _)| path.starts_with(root));
            if !owner.is_some_and(|(root, _)| root == *checkout_root) {
                continue;
            }
            let relative = path.strip_prefix(checkout_root).expect("owner covers path");
            let Some(relative) = relative.to_str() else {
                continue;
            };
            positions.push(position);
            paths.push(relative.replace('\\', "/").into_bytes());
        }
        if paths.is_empty() {
            continue;
        }
        let found = checkout
            .checkout()
            .todo_markers(
                view,
                &paths,
                crate::inspect::scanners::source_text::MAX_SOURCE_BYTES,
            )
            .map_err(|error| error.to_string())?;
        for (position, todos) in positions.into_iter().zip(found) {
            use crate::data_layer::checkout::PathTodos;
            match todos {
                PathTodos::Recorded(Some(todos)) => {
                    if let Some(FileTodos::Scanned(items)) =
                        file_todos(&scope_files[position], todos)
                    {
                        if let Some(FileTodos::Counted { items: detail, .. }) = &mut files[position]
                        {
                            *detail = items;
                        }
                    }
                }
                PathTodos::Changed => {
                    *changed = true;
                    return Ok((StoredTodos::Pending, true));
                }
                // A concurrent edit can make the view's record unavailable.
                _ => return Ok((StoredTodos::Pending, true)),
            }
        }
    }
    Ok((
        StoredTodos::Files {
            files: files
                .into_iter()
                .map(|todos| todos.unwrap_or(FileTodos::Skipped(TODOS_OUTSIDE_REPOSITORIES)))
                .collect(),
            unindexed: unindexed
                .into_iter()
                .map(|(_, relative)| relative)
                .collect(),
        },
        false,
    ))
}

/// Whether the count never reads the file at `path`, whatever the store
/// holds for it: plain JSON, which has no comments.
fn file_todos_skip(path: &Path) -> bool {
    crate::inspect::scanners::todos::path_todo_language(path).is_none()
}

/// Sets up an index-store checkout for `root` and waits for its call graph
/// to publish so the TODO scanner can read the stored records.
#[cfg(test)]
pub(super) fn bind_published_for_test(root: &Path) -> super::test_support::CheckoutFixture {
    super::test_support::CheckoutFixture::open(root, true)
}
