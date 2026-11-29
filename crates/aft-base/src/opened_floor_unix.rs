use super::*;
use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

/// Clock difference allowed between filesystem change times and the system clock.
const CLOCK_SLACK: Duration = Duration::from_secs(2);
// Bound both the amount of filesystem work and the time spent on a walk.
// The time budget leaves room for ordinary credential trees on loaded hosts.
const WALK_ENTRY_LIMIT: usize = 20_000;
const WALK_TIME_LIMIT: Duration = Duration::from_secs(5);
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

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
                    while background
                        .run_one(|roots| Index::build(roots, WALK_ENTRY_LIMIT, WALK_TIME_LIMIT))
                    {
                    }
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

#[derive(Default)]
struct IndexWorker {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    roots: Arc<Roots>,
    // Results from an older root set may not answer opens in the new one.
    generation: u64,
    index: Option<(u64, Index)>,
    building: bool,
    next_build: Option<Instant>,
    retry_delay: Option<Duration>,
    stopped: bool,
    #[cfg(test)]
    waiting_opens: usize,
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
            self.changed.notify_all();
        }
    }

    fn stop(&self) {
        self.state.lock().stopped = true;
        self.changed.notify_all();
    }

    /// Wait for the next scheduled walk and publish its result. Only the worker
    /// calls this; neither the walk nor its logging holds the state lock.
    fn run_one(&self, build: impl FnOnce(&Roots) -> Index) -> bool {
        let mut state = self.state.lock();
        let (generation, roots) = loop {
            if state.stopped {
                return false;
            }
            if let Some(at) = state.next_build {
                if Instant::now() >= at {
                    state.next_build = None;
                    state.building = true;
                    break (state.generation, state.roots.clone());
                }
                self.changed.wait_until(&mut state, at);
            } else {
                self.changed.wait(&mut state);
            }
        };
        drop(state);

        let index = build(&roots);
        let elapsed = index.walk_started.elapsed();
        let stopped = index.stopped;
        let examined = index.examined;
        let entries = index.entries.len();
        let root_count = roots.trees.len() + roots.data_roots.len();

        let mut state = self.state.lock();
        state.building = false;
        if state.generation == generation {
            if stopped.is_some() {
                let delay = state.retry_delay.unwrap_or(FIRST_RETRY_DELAY);
                state.next_build = Some(Instant::now() + delay);
                state.retry_delay = Some((delay * 2).min(MAX_RETRY_DELAY));
            } else {
                state.retry_delay = None;
            }
            let old = state.index.replace((generation, index));
            self.changed.notify_all();
            drop(state);
            drop(old);
        } else {
            // A root was added during the walk. Registration already scheduled
            // a new one; do not publish a verdict or defer it with a retry.
            self.changed.notify_all();
            drop(state);
        }

        if let Some(reason) = stopped {
            log::warn!(
                "[aft] protected-file index hit the {reason} after admitting {examined} entries across {root_count} roots in {elapsed:?}; unknown multi-link files are refused until a complete walk"
            );
        } else {
            log::debug!(
                "[aft] protected-file index recorded {entries} multi-link identities after admitting {examined} entries across {root_count} roots in {elapsed:?}"
            );
        }
        true
    }

    fn check(&self, path: &Path, metadata: &Metadata, at: Option<Instant>) -> io::Result<()> {
        if metadata.nlink() <= 1 {
            return Ok(());
        }
        let observed = Instant::now();
        let deadline = crate::bounded_io::content_open_deadline(at);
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
            if let Some((_, index)) = state.index.as_ref().filter(|(g, _)| *g == state.generation) {
                // A walk started before the handle was statted may already
                // have passed a newly linked protected file. A later walk
                // covers the change even if the file is still within the slack.
                let ready = if index.stopped.is_none() {
                    index.predates(changed) || index.walk_started > observed
                } else {
                    !state.building
                };
                if ready {
                    break index.verdict(identity);
                }
            }
            if Instant::now() >= deadline {
                return Err(crate::bounded_io::content_open_timed_out(path));
            }
            if !state.building && state.next_build.is_none() {
                state.next_build = Some(Instant::now());
                self.changed.notify_all();
            }
            #[cfg(test)]
            {
                state.waiting_opens += 1;
                self.changed.notify_all();
            }
            self.changed.wait_until(&mut state, deadline);
            #[cfg(test)]
            {
                state.waiting_opens -= 1;
            }
            if Instant::now() >= deadline {
                return Err(crate::bounded_io::content_open_timed_out(path));
            }
        };
        let Some(protected) = verdict else {
            return Ok(());
        };
        let roots = Arc::clone(&state.roots);
        drop(state);
        if is_protected_location(path, &roots) {
            Ok(())
        } else {
            Err(refusal(path, protected))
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
    stopped: Option<WalkBound>,
    examined: usize,
    entries: HashMap<(u64, u64), PathBuf>,
}

impl Index {
    pub(super) fn build(roots: &Roots, entry_limit: usize, time_limit: Duration) -> Self {
        let walk_started = Instant::now();
        let built_at = SystemTime::now();
        let mut walk = Walk {
            entries: HashMap::new(),
            examined: 0,
            stopped: None,
            entry_limit,
            deadline: walk_started + time_limit,
        };
        for tree in &roots.trees {
            walk.tree(tree);
        }
        for root in &roots.data_roots {
            for folder in CLOSED_DATA_FOLDERS {
                walk.tree(&root.join(folder));
            }
            walk.credential_names(root);
        }
        // The last filesystem call can itself run past the limit.
        walk.time_remaining();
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
enum WalkBound {
    EntryCap,
    TimeLimit,
}

impl std::fmt::Display for WalkBound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::EntryCap => "entry cap",
            Self::TimeLimit => "time limit",
        })
    }
}

struct Walk {
    entries: HashMap<(u64, u64), PathBuf>,
    examined: usize,
    stopped: Option<WalkBound>,
    entry_limit: usize,
    deadline: Instant,
}

impl Walk {
    fn time_remaining(&mut self) -> bool {
        if self.stopped.is_some() {
            return false;
        }
        if Instant::now() >= self.deadline {
            self.stopped = Some(WalkBound::TimeLimit);
            return false;
        }
        true
    }

    /// Count one more entry, or stop the walk at its bound.
    fn admit(&mut self) -> bool {
        if !self.time_remaining() {
            return false;
        }
        if self.examined >= self.entry_limit {
            self.stopped = Some(WalkBound::EntryCap);
            return false;
        }
        self.examined += 1;
        true
    }

    /// Record a multi-link regular file. Only `lstat` is used, so no
    /// protected file (a live database included) is ever opened.
    fn note(&mut self, path: &Path, metadata: &Metadata) {
        if metadata.is_file() && metadata.nlink() > 1 {
            self.entries
                .insert((metadata.dev(), metadata.ino()), path.to_path_buf());
        }
    }

    fn tree(&mut self, root: &Path) {
        if !self.admit() {
            return;
        }
        let Ok(metadata) = std::fs::symlink_metadata(root) else {
            return;
        };
        if !metadata.is_dir() {
            self.note(root, &metadata);
            return;
        }
        // Stay on the root's filesystem: a mount below a protected folder
        // (a network share under /run/user, for example) is not walked.
        let device = metadata.dev();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            if !self.time_remaining() {
                return;
            }
            // A folder this process cannot list is skipped, not treated
            // as an incomplete walk: other users' runtime folders under
            // /run/user are unreadable by design.
            let Ok(entries) = std::fs::read_dir(&directory) else {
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
                        pending.push(path);
                    }
                } else {
                    self.note(&path, &metadata);
                }
            }
        }
    }

    /// Credential-named files in a CortexKit data root's top level and in
    /// each module folder's top level. Deeper folders hold module data
    /// and checkouts, which are too large to walk.
    fn credential_names(&mut self, root: &Path) {
        let mut folders = vec![(root.to_path_buf(), true)];
        while let Some((folder, descend)) = folders.pop() {
            if !self.time_remaining() {
                return;
            }
            let Ok(entries) = std::fs::read_dir(&folder) else {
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
                        folders.push((path, false));
                    }
                } else if matches!(
                    crate::cortexkit_data::floor(root, &path, false),
                    Some(crate::cortexkit_data::Floor::Credential)
                ) {
                    self.note(&path, &metadata);
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "opened_floor_worker_tests.rs"]
mod tests;
