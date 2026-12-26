use super::*;
use parking_lot::{Condvar, Mutex};
use std::borrow::Cow;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime};

/// Clock difference allowed between filesystem change times and the system clock.
const CLOCK_SLACK: Duration = Duration::from_secs(2);
/// Bounds the memory of the index, about 100 bytes for each entry. The time
/// limit below bounds the walk itself. Programs keep more than their logins in
/// a protected folder: the logs of `gcloud` alone can be tens of thousands of
/// files.
const WALK_ENTRY_LIMIT: usize = 400_000;
/// The time limit of the first walk. It leaves room in the I/O budget for two
/// walks: a recent file may need a second one if the first was already in
/// progress. It is also the longest an open waits for a running walk once
/// another walk of the same roots was incomplete.
const WALK_TIME_LIMIT: Duration = Duration::from_secs(2);
/// A walk that runs out of time doubles the limit for the next one, up to this.
/// Opens keep their own deadline, so only the background thread runs this long.
const MAX_WALK_TIME_LIMIT: Duration = Duration::from_secs(60);
/// Most entries a complete index may hold after incomplete walks added theirs.
/// Files that come and go could otherwise make it grow for as long as no walk
/// completes.
const MERGED_ENTRY_LIMIT: usize = 2 * WALK_ENTRY_LIMIT;
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(15);
/// The same after walks that met the entry limit. Only fewer files can help
/// then, so there is no point in counting that many every few seconds.
const MAX_CAPPED_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

static WORKER: OnceLock<Arc<IndexWorker>> = OnceLock::new();

pub(super) fn register(
    trees: impl IntoIterator<Item = PathBuf>,
    data_roots: impl IntoIterator<Item = PathBuf>,
) {
    WORKER
        .get_or_init(|| {
            let worker = Arc::new(IndexWorker::default());
            let background = Arc::clone(&worker);
            if let Err(error) = std::thread::Builder::new()
                .name("aft-protected-file-index".into())
                .spawn(move || {
                    while background.run_one(|roots, time_limit, interrupted| {
                        Index::build(roots, WALK_ENTRY_LIMIT, time_limit, interrupted)
                    }) {}
                })
            {
                worker.stop();
                log::warn!("[aft] could not start the protected-file index worker: {error}");
            }
            worker
        })
        .register(trees, data_roots);
}

pub(super) fn check(path: &Path, metadata: &Metadata, at: Option<Instant>) -> io::Result<()> {
    WORKER
        .get()
        .map_or(Ok(()), |worker| worker.check(path, metadata, at))
}

/// A file was refused without an answer. A walk that starts after this and is
/// complete tells the listeners.
pub(super) fn note_unanswered() {
    if let Some(worker) = WORKER.get() {
        worker.note_unanswered();
    }
}

#[derive(Default)]
struct IndexWorker {
    state: Mutex<State>,
    changed: Condvar,
    /// Tells the running walk that its result is no longer wanted. Written
    /// only under the state lock, so a walk never starts with an old request.
    interrupted: AtomicBool,
}

#[derive(Default)]
struct State {
    roots: Arc<Roots>,
    // Results from an older root set may not answer opens in the new one.
    generation: u64,
    index: Option<(u64, Index)>,
    /// Whether the last walk recorded for `index` was incomplete. A complete
    /// `index` outlives such a walk, so its own `stopped` does not tell.
    last_walk_incomplete: bool,
    /// When the running walk started.
    building: Option<Instant>,
    next_build: Option<Instant>,
    retry_delay: Option<Duration>,
    /// The time limit for the next walk, once a walk ran out of time. It is
    /// never lowered: the root set only grows, so later walks need as long.
    time_limit: Option<Duration>,
    stopped: bool,
    /// A scan left a file out that may be an ordinary one.
    unanswered: bool,
    #[cfg(test)]
    waiting_opens: usize,
}

impl State {
    /// Pause at least as long as the incomplete walk took, so that walks that
    /// keep failing occupy the thread at most half the time.
    fn schedule_retry(&mut self, now: Instant, walked: Duration, stopped: WalkStop) {
        let delay = self.retry_delay.unwrap_or(FIRST_RETRY_DELAY);
        self.next_build = Some(now + delay.max(walked));
        self.retry_delay = Some((delay * 2).min(match stopped {
            WalkStop::EntryCap => MAX_CAPPED_RETRY_DELAY,
            _ => MAX_RETRY_DELAY,
        }));
    }

    /// Store a walk's result and return the index it replaced.
    ///
    /// An incomplete walk leaves a complete index of the same roots in place,
    /// because that index can still clear files unchanged since it was built.
    /// The files the incomplete walk found are added to it: moving a folder
    /// under a protected root leaves the change times of its files alone, so
    /// only the walk shows that they are protected now. They stay until a
    /// complete walk, as the next incomplete one may stop before them.
    fn record(&mut self, generation: u64, index: Index) -> Option<(u64, Index)> {
        self.last_walk_incomplete = index.stopped.is_some();
        match &mut self.index {
            Some((current, complete))
                if *current == generation
                    && complete.stopped.is_none()
                    && index.stopped.is_some() =>
            {
                complete.entries.extend(index.entries);
                if complete.entries.len() > MERGED_ENTRY_LIMIT {
                    // Too large to keep adding to. As an incomplete index it
                    // clears nothing, and the next result replaces it.
                    complete.stopped = index.stopped;
                }
                None
            }
            _ => self.index.replace((generation, index)),
        }
    }
}

struct BuildGuard<'a> {
    worker: &'a IndexWorker,
    generation: u64,
    root_count: usize,
    started: Instant,
    time_limit: Duration,
    index: Option<Index>,
}

impl Drop for BuildGuard<'_> {
    fn drop(&mut self) {
        let index = self.index.take().unwrap_or_else(|| Index {
            built_at: SystemTime::now(),
            walk_started: self.started,
            stopped: Some(WalkStop::Panicked),
            examined: 0,
            entries: HashMap::new(),
        });
        self.worker
            .publish(self.generation, self.root_count, self.time_limit, index);
    }
}

impl IndexWorker {
    fn register(
        &self,
        trees: impl IntoIterator<Item = PathBuf>,
        data_roots: impl IntoIterator<Item = PathBuf>,
    ) {
        let mut state = self.state.lock();
        if Arc::make_mut(&mut state.roots).extend(trees, data_roots) {
            state.generation += 1;
            state.retry_delay = None;
            state.next_build = Some(Instant::now());
            // Opens wait for a walk of the new roots, so don't let one that
            // can no longer answer them hold the worker.
            self.interrupted.store(true, Ordering::Relaxed);
            self.changed.notify_all();
        }
    }

    fn note_unanswered(&self) {
        let mut state = self.state.lock();
        state.unanswered = true;
        if state.building.is_none() && state.next_build.is_none() {
            state.next_build = Some(Instant::now());
            self.changed.notify_all();
        }
    }

    fn stop(&self) {
        let mut state = self.state.lock();
        state.stopped = true;
        self.interrupted.store(true, Ordering::Relaxed);
        drop(state);
        self.changed.notify_all();
    }

    /// Wait for the next scheduled walk and publish its result. Only the worker
    /// calls this; neither the walk nor its logging holds the state lock.
    fn run_one(&self, build: impl FnOnce(&Roots, Duration, &AtomicBool) -> Index) -> bool {
        let mut state = self.state.lock();
        let (generation, roots, time_limit, started) = loop {
            if state.stopped {
                return false;
            }
            if let Some(at) = state.next_build {
                let now = Instant::now();
                if now >= at {
                    state.next_build = None;
                    state.building = Some(now);
                    self.interrupted.store(false, Ordering::Relaxed);
                    let time_limit = state.time_limit.unwrap_or(WALK_TIME_LIMIT);
                    break (state.generation, state.roots.clone(), time_limit, now);
                }
                self.changed.wait_until(&mut state, at);
            } else {
                self.changed.wait(&mut state);
            }
        };
        drop(state);

        let mut guard = BuildGuard {
            worker: self,
            generation,
            root_count: roots.trees.len() + roots.data_roots.len(),
            started,
            time_limit,
            index: None,
        };
        // After a panic, publish an incomplete walk and let the same worker retry.
        guard.index = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            build(&roots, time_limit, &self.interrupted)
        }))
        .ok();
        true
    }

    fn publish(&self, generation: u64, root_count: usize, time_limit: Duration, index: Index) {
        let elapsed = index.walk_started.elapsed();
        let stopped = index.stopped;
        let examined = index.examined;
        let entries = index.entries.len();

        let mut state = self.state.lock();
        state.building = None;
        if stopped == Some(WalkStop::TimeLimit) {
            state.time_limit = Some((time_limit * 2).min(MAX_WALK_TIME_LIMIT));
        }
        if state.generation == generation && stopped != Some(WalkStop::Interrupted) {
            if let Some(reason) = stopped {
                state.schedule_retry(Instant::now(), elapsed, reason);
            } else {
                state.retry_delay = None;
            }
            let old = state.record(generation, index);
            let has_answers = stopped.is_none() && std::mem::take(&mut state.unanswered);
            self.changed.notify_all();
            drop(state);
            drop(old);
            if has_answers {
                let listeners: Vec<_> = LISTENERS.lock().iter().filter_map(Weak::upgrade).collect();
                for listener in listeners {
                    listener();
                }
            }
        } else {
            // The worker is stopping, or a root was added during the walk.
            // Registration already scheduled a new walk; do not publish a
            // verdict or defer it with a retry.
            self.changed.notify_all();
            drop(state);
        }

        match stopped {
            Some(WalkStop::Interrupted) => log::debug!(
                "[aft] protected-file index walk interrupted after admitting {examined} entries across {root_count} roots in {elapsed:?}"
            ),
            Some(reason) => log::warn!(
                "[aft] protected-file index stopped ({reason}) after admitting {examined} entries across {root_count} roots in {elapsed:?} with a time limit of {time_limit:?}; unknown multi-link files are refused until a complete walk"
            ),
            None => log::debug!(
                "[aft] protected-file index recorded {entries} file identities after admitting {examined} entries across {root_count} roots in {elapsed:?}"
            ),
        }
    }

    fn check(&self, path: &Path, metadata: &Metadata, at: Option<Instant>) -> io::Result<()> {
        self.check_links(path, metadata, metadata.nlink(), at)
    }

    /// [`Self::check`] with the link count passed in, so tests can stand in
    /// for a filesystem that reports a stale count.
    fn check_links(
        &self,
        path: &Path,
        metadata: &Metadata,
        links: u64,
        at: Option<Instant>,
    ) -> io::Result<()> {
        if links <= 1 {
            return self.check_single_link(path, metadata);
        }
        let _floor = crate::bounded_io::checking_opened_floor(path);
        let observed = Instant::now();
        let deadline = crate::bounded_io::content_open_deadline(at);
        #[cfg(test)]
        crate::bounded_io::regression_tests::pause_opened_floor_if_requested(path);
        let identity = (metadata.dev(), metadata.ino());
        let changed = change_time(metadata);
        let mut state = self.state.lock();
        let verdict = loop {
            if state.generation == 0 {
                return Ok(());
            }
            if state.stopped {
                break Some(None);
            }
            let mut wait_until = deadline;
            if let Some((_, index)) = state.index.as_ref().filter(|(g, _)| *g == state.generation) {
                // A walk started before the handle was statted may already
                // have passed a newly linked protected file. A later walk
                // covers the change even if the file is still within the slack.
                if index.stopped.is_none()
                    && (index.predates(changed) || index.walk_started > observed)
                {
                    break index.verdict(identity);
                }
                if state.last_walk_incomplete {
                    // A running walk may still clear the file, but it can take
                    // far longer than the open may wait. Wait only while it is
                    // as young as a walk with the first limit; otherwise each
                    // open of such a file would use up its whole deadline.
                    match state.building.map(|started| started + WALK_TIME_LIMIT) {
                        Some(end) if Instant::now() < end => wait_until = deadline.min(end),
                        _ => break Some(index.entries.get(&identity).cloned()),
                    }
                }
            }
            if Instant::now() >= deadline {
                break Some(None);
            }
            if state.building.is_none() && state.next_build.is_none() {
                state.next_build = Some(Instant::now());
                self.changed.notify_all();
            }
            #[cfg(test)]
            {
                state.waiting_opens += 1;
                self.changed.notify_all();
            }
            self.changed.wait_until(&mut state, wait_until);
            #[cfg(test)]
            {
                state.waiting_opens -= 1;
            }
            if Instant::now() >= deadline {
                break Some(None);
            }
        };
        let Some(protected) = verdict else {
            return Ok(());
        };
        let roots = Arc::clone(&state.roots);
        drop(state);
        if was_judged_by_name(path, &roots) {
            Ok(())
        } else {
            Err(refusal(path, protected))
        }
    }
}

impl IndexWorker {
    /// A file that reports one link normally has only the name the path
    /// policy already judged, so it never waits for a walk. The count can be
    /// stale, though: on a macOS virtio-fs shared folder, a name that gained
    /// a second name elsewhere keeps reporting one link, and its old change
    /// time, for up to about a second after `link()`. So the identity is still
    /// looked up in the published index, without waiting, and an alias to a
    /// protected file the last walk recorded is refused.
    ///
    /// Not caught: a protected name linked to the opened file after the last
    /// walk, when the open falls inside that stale window. Only a walk can find
    /// such a name, and walking before every single-link open would make each
    /// read wait for a whole walk.
    fn check_single_link(&self, path: &Path, metadata: &Metadata) -> io::Result<()> {
        let identity = (metadata.dev(), metadata.ino());
        let state = self.state.lock();
        // Roots only grow, so an index from an older root set still names
        // protected files; it just may not name all of them.
        let Some(protected) = state
            .index
            .as_ref()
            .and_then(|(_, index)| index.entries.get(&identity).cloned())
        else {
            return Ok(());
        };
        let roots = Arc::clone(&state.roots);
        drop(state);
        // A protected file opened by its own name was judged by that name.
        // The opened spelling may differ from the walked one (a symlinked
        // folder, for example), so the resolved spelling counts too.
        if was_judged_by_name(path, &roots)
            || std::fs::canonicalize(path).is_ok_and(|real| was_judged_by_name(&real, &roots))
        {
            return Ok(());
        }
        // Every file under a protected root is indexed, so a protected file
        // deleted after the walk can leave its inode number to an unrelated
        // new file. Refuse only while the protected name still has this
        // identity. `stat` follows a protected root that is itself a symlink
        // and never opens the protected file.
        match std::fs::metadata(&protected) {
            Ok(current) if (current.dev(), current.ino()) != identity => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => Err(refusal(path, Some(protected))),
        }
    }
}

fn change_time(metadata: &Metadata) -> SystemTime {
    match (
        u64::try_from(metadata.ctime()),
        u32::try_from(metadata.ctime_nsec()),
    ) {
        (Ok(seconds), Ok(nanos)) => {
            SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos.min(999_999_999))
        }
        // A change time before 1970 is long before any index build.
        _ => SystemTime::UNIX_EPOCH,
    }
}

pub(super) struct Index {
    built_at: SystemTime,
    walk_started: Instant,
    stopped: Option<WalkStop>,
    examined: usize,
    entries: HashMap<(u64, u64), PathBuf>,
}

impl Index {
    /// Walk the roots until a limit is reached or `interrupted` is set.
    pub(super) fn build(
        roots: &Roots,
        entry_limit: usize,
        time_limit: Duration,
        interrupted: &AtomicBool,
    ) -> Self {
        let walk_started = Instant::now();
        let built_at = SystemTime::now();
        let mut walk = Walk {
            entries: HashMap::new(),
            examined: 0,
            stopped: None,
            entry_limit,
            deadline: walk_started + time_limit,
            interrupted,
            // SAFETY: geteuid has no arguments and does not access caller memory.
            euid: unsafe { libc::geteuid() },
        };
        for tree in &roots.trees {
            walk.tree(tree, tree);
        }
        for root in &roots.data_roots {
            walk.data_root(root);
        }
        // The last filesystem call can itself run past the limit.
        walk.may_continue();
        Self {
            built_at,
            walk_started,
            stopped: walk.stopped,
            examined: walk.examined,
            entries: walk.entries,
        }
    }

    fn predates(&self, changed: SystemTime) -> bool {
        changed
            .checked_add(CLOCK_SLACK)
            .is_some_and(|changed| changed < self.built_at)
    }

    /// `Some` when the file must be refused, with the protected name when
    /// known. An incomplete walk cannot clear an unknown multi-link file.
    pub(super) fn verdict(&self, identity: (u64, u64)) -> Option<Option<PathBuf>> {
        if let Some(protected) = self.entries.get(&identity) {
            return Some(Some(protected.clone()));
        }
        self.stopped.is_some().then_some(None)
    }

    #[cfg(test)]
    pub(super) fn summary(&self) -> (bool, usize) {
        (self.stopped.is_none(), self.examined)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalkStop {
    EntryCap,
    TimeLimit,
    /// The worker is stopping or a root was added; the result is not published.
    Interrupted,
    Panicked,
    UnreadableDirectory,
    UnresolvedRoot,
}

impl std::fmt::Display for WalkStop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::EntryCap => "entry cap",
            Self::TimeLimit => "time limit",
            Self::Interrupted => "interrupted",
            Self::Panicked => "walker panicked",
            Self::UnreadableDirectory => "unreadable owned directory",
            Self::UnresolvedRoot => "unresolved symlink root",
        })
    }
}

struct Walk<'a> {
    entries: HashMap<(u64, u64), PathBuf>,
    examined: usize,
    stopped: Option<WalkStop>,
    entry_limit: usize,
    deadline: Instant,
    interrupted: &'a AtomicBool,
    euid: u32,
}

impl Walk<'_> {
    fn may_continue(&mut self) -> bool {
        if self.stopped.is_some() {
            return false;
        }
        if self.interrupted.load(Ordering::Relaxed) {
            self.stopped = Some(WalkStop::Interrupted);
            return false;
        }
        if Instant::now() >= self.deadline {
            self.stopped = Some(WalkStop::TimeLimit);
            return false;
        }
        true
    }

    /// Count one more entry, or stop the walk at its bound.
    fn admit(&mut self) -> bool {
        if !self.may_continue() {
            return false;
        }
        if self.examined >= self.entry_limit {
            self.stopped = Some(WalkStop::EntryCap);
            return false;
        }
        self.examined += 1;
        true
    }

    /// Record a regular file, whatever link count `lstat` reports for it.
    /// Some filesystems report a stale count for a name that gained a second
    /// name elsewhere (a macOS virtio-fs shared folder keeps answering 1 for
    /// the old name after `link()`), so the walk cannot use the count to skip
    /// a protected file. Only `lstat` is used, so no protected file (a live
    /// database included) is ever opened.
    fn note(&mut self, path: &Path, metadata: &Metadata, root: &Path, protected_root: &Path) {
        if metadata.is_file() {
            // Keep the protected spelling even when the walk used a resolved root.
            let protected = if root == path {
                protected_root.to_path_buf()
            } else {
                protected_root.join(path.strip_prefix(root).expect("walk path under root"))
            };
            self.entries
                .insert((metadata.dev(), metadata.ino()), protected);
        }
    }

    // Only roots may follow symlinks. A missing ordinary root is common, but
    // an existing symlink whose target can't be resolved leaves a gap.
    fn resolve_root<'r>(&mut self, root: &'r Path) -> Option<(Cow<'r, Path>, Metadata)> {
        let metadata = std::fs::symlink_metadata(root).ok()?;
        if !metadata.is_symlink() {
            return Some((Cow::Borrowed(root), metadata));
        }
        let resolved = (|| {
            if !self.may_continue() {
                return None;
            }
            let path = std::fs::canonicalize(root).ok()?;
            if !self.may_continue() {
                return None;
            }
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            (!metadata.is_symlink()).then_some((Cow::Owned(path), metadata))
        })();
        if resolved.is_none() {
            self.stopped.get_or_insert(WalkStop::UnresolvedRoot);
        }
        resolved
    }

    fn read_dir(&mut self, path: &Path, owner: u32) -> Option<std::fs::ReadDir> {
        match std::fs::read_dir(path) {
            Ok(entries) => Some(entries),
            Err(error) => {
                // A searchable directory can hide names from its owner. Other
                // users' runtime directories and OS privacy denials stay skipped.
                if error.raw_os_error() == Some(libc::EACCES) && owner == self.euid {
                    self.stopped = Some(WalkStop::UnreadableDirectory);
                }
                None
            }
        }
    }

    fn tree(&mut self, root: &Path, protected_root: &Path) {
        if !self.may_continue() {
            return;
        }
        let Some((root, metadata)) = self.resolve_root(root) else {
            return;
        };
        // Most listed login files don't exist, so a missing root doesn't use
        // up the entry limit.
        if !self.admit() {
            return;
        }
        if !metadata.is_dir() {
            self.note(&root, &metadata, &root, protected_root);
            return;
        }
        // Stay on the root's filesystem: a mount below a protected folder
        // (a network share under /run/user, for example) is not walked.
        let device = metadata.dev();
        let mut pending = vec![(root.to_path_buf(), metadata.uid())];
        while let Some((directory, owner)) = pending.pop() {
            if !self.may_continue() {
                return;
            }
            let Some(entries) = self.read_dir(&directory, owner) else {
                continue;
            };
            for entry in entries.flatten() {
                if !self.admit() {
                    return;
                }
                let path = entry.path();
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if metadata.is_dir() {
                    if metadata.dev() == device {
                        pending.push((path, metadata.uid()));
                    }
                } else {
                    self.note(&path, &metadata, &root, protected_root);
                }
            }
        }
    }

    fn data_root(&mut self, protected_root: &Path) {
        if !self.may_continue() {
            return;
        }
        let Some((root, metadata)) = self.resolve_root(protected_root) else {
            return;
        };
        if !metadata.is_dir() {
            return;
        }
        for folder in CLOSED_DATA_FOLDERS {
            self.tree(&root.join(folder), &protected_root.join(folder));
        }
        self.credential_names(&root, protected_root, metadata.uid());
    }

    /// Credential-named files in a CortexKit data root's top level and in
    /// each module folder's top level. Deeper folders hold module data
    /// and checkouts, which are too large to walk.
    fn credential_names(&mut self, root: &Path, protected_root: &Path, owner: u32) {
        let mut folders = vec![(root.to_path_buf(), owner, true)];
        while let Some((folder, owner, descend)) = folders.pop() {
            if !self.may_continue() {
                return;
            }
            let Some(entries) = self.read_dir(&folder, owner) else {
                continue;
            };
            for entry in entries.flatten() {
                if !self.admit() {
                    return;
                }
                let path = entry.path();
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if metadata.is_dir() {
                    let closed = CLOSED_DATA_FOLDERS
                        .iter()
                        .any(|name| entry.file_name() == std::ffi::OsStr::new(name));
                    if descend && !closed {
                        folders.push((path, metadata.uid(), false));
                    }
                } else if matches!(
                    crate::cortexkit_data::floor(root, &path, false),
                    Some(crate::cortexkit_data::Floor::Credential)
                ) {
                    self.note(&path, &metadata, root, protected_root);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "opened_floor_worker_tests.rs"]
mod tests;
