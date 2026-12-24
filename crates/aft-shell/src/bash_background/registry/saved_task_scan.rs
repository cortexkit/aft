//! Which saved tasks may still run for a scope without any registry of this
//! process holding them.
//!
//! An earlier AFT process can leave commands running whose only trace here is
//! their saved record. `bash.kill_scope` must find them, but a storage folder
//! can hold tens of thousands of records of finished tasks, so reading them
//! all on every call takes longer than its caller waits. One background scan
//! per process reads each record once and lists the unfinished tasks that
//! belong to a scope.
//!
//! The list can't be final after that scan: a previous daemon instance that
//! is still draining, or another daemon on the same storage, can save a new
//! task at any time. Every call therefore makes a further pass, which reads
//! only the task folders that appeared since the last one. Creating a task
//! folder changes the modification time of its session folder, so a session
//! folder with an unchanged time isn't even listed.
//!
//! What a scan learned outlives the process in one file (`saved_task_file`),
//! so the first pass after a restart is such a further pass too. That is safe
//! because the file only names a task as finished if its record said so, and a
//! finished task never runs again: its id is random and used once, and no
//! writer sets a finished record back. Every other task it knows is read again,
//! and a task it doesn't know shows as a changed session folder or as an id
//! that isn't in the file. This also holds if the file is older than another
//! process's work, for example because two processes write it in turn or an
//! AFT version without the file ran in between.

use super::recovery::record_read_failed;
use super::saved_task_file::{self, SavedFolder};
use super::*;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::Condvar;
use subc_protocol::scope::ScopeStamp;
use task_records::ScopeKey;

/// How long one call waits for the scan. Its caller gives up after 25 s, and
/// stopping remote tasks afterwards can take another 10 s.
const SCAN_WAIT: Duration = Duration::from_secs(5);
/// Records and session folders examined between two rests of the start scan.
const STEP: usize = 32;
/// The start scan rests for as long as its last step took, up to this.
const MAX_REST: Duration = Duration::from_millis(50);
/// A folder changed this recently can change again without a new modification
/// time, because some filesystems store times in steps of up to two seconds.
const MODIFIED_SETTLES: Duration = Duration::from_secs(3);
/// A launch creates its task folder shortly before it writes the record.
const LAUNCH_GRACE: Duration = Duration::from_secs(60);
/// The least time between two saves of what the scan knows, apart from the
/// one when the daemon drains.
const SAVE_EVERY: Duration = Duration::from_secs(10 * 60);
const UNFINISHED_CHECK: &str = "AFT could not finish checking for running tasks.";

/// The unfinished scoped tasks of one session folder, by task id.
type ScopedTasks = HashMap<String, ScopeKey>;

/// What the passes already know about one session folder.
#[derive(Default)]
struct SessionFolder {
    /// The folder's modification time when it was last listed, if a later
    /// change is certain to show as a different time.
    listed: Option<SystemTime>,
    /// Listing it failed for a reason that only another process may overcome.
    unlistable: bool,
    /// Tasks that need no further look: finished, without a scope, or in the
    /// list of unfinished tasks. Ids are 64 random bits, kept as a number
    /// because there can be tens of thousands.
    settled: HashSet<u64>,
    /// Listed tasks that couldn't be settled yet.
    open: Vec<String>,
    /// Tasks this process needn't look at again although their record didn't
    /// say that they finished. The next process looks again: it may be able
    /// to read a record that this build or user couldn't.
    unproven: HashSet<String>,
    /// Tasks that ended in this process. Their record normally says so too,
    /// which is checked before they are saved as finished.
    ended: HashSet<String>,
}

impl SessionFolder {
    /// What the next process may rely on.
    fn to_save(
        &self,
        storage_root: &Path,
        path: &Path,
        unfinished: Option<&ScopedTasks>,
    ) -> Option<SavedFolder> {
        let mut saved = SavedFolder::at(storage_root, path)?;
        saved.listed = self.listed.filter(|_| !self.unlistable);
        saved.unfinished = unfinished
            .into_iter()
            .flatten()
            .map(|(task_id, scope)| (task_id.clone(), scope.clone()))
            .collect();
        saved.open = self
            .open
            .iter()
            .chain(&self.unproven)
            .chain(&self.ended)
            .cloned()
            .collect();
        let not_finished: HashSet<u64> = saved
            .unfinished
            .iter()
            .map(|(task_id, _)| task_id)
            .chain(&saved.open)
            .filter_map(|task_id| numeric_id(task_id))
            .collect();
        saved.finished = self.settled.difference(&not_finished).copied().collect();
        Some(saved)
    }
}

/// One session folder a pass must look into.
struct Visit {
    path: PathBuf,
    modified: SystemTime,
    /// When `modified` was read.
    looked_at: SystemTime,
}

/// The part of a pass that changes while it runs.
#[derive(Default)]
struct Work {
    /// Every known session folder except the one being examined.
    folders: HashMap<PathBuf, SessionFolder>,
    /// The folders still to visit, the next one last.
    waiting: Vec<Visit>,
    sessions: usize,
    read: usize,
    unread: Unread,
    damaged: Vec<String>,
    changed: bool,
}

/// A pass in progress. The first one can take many minutes, so a drain must
/// be able to save what it has settled so far.
struct Pass {
    number: u64,
    began: Instant,
    /// The registries whose tasks the pass needn't read.
    live: Vec<BgTaskRegistry>,
    // Never held during file I/O, nor while locking the scan's state.
    work: Mutex<Work>,
}

impl Pass {
    fn work(&self) -> std::sync::MutexGuard<'_, Work> {
        self.work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Default)]
struct ScanState {
    /// What is known between two passes; a pass takes it over.
    folders: HashMap<PathBuf, SessionFolder>,
    unfinished: HashMap<PathBuf, ScopedTasks>,
    pass: Option<Arc<Pass>>,
    /// Passes are numbered from 1; a call needs one that started after it.
    started: u64,
    finished: u64,
    wanted: u64,
    running: bool,
    waiting_calls: usize,
    /// The registries of the latest call, to skip records of tasks they hold.
    live: Vec<BgTaskRegistry>,
    unread: Unread,
    /// Something was learned that the file doesn't hold.
    changed: bool,
    saved_at: Option<Instant>,
}

impl ScanState {
    /// Use the known session folders, wherever they are, together with the
    /// unfinished tasks.
    fn with_folders<R>(
        &mut self,
        work: impl FnOnce(&mut HashMap<PathBuf, SessionFolder>, &HashMap<PathBuf, ScopedTasks>) -> R,
    ) -> R {
        match &self.pass {
            Some(pass) => work(&mut pass.work().folders, &self.unfinished),
            None => work(&mut self.folders, &self.unfinished),
        }
    }
}

/// What a pass couldn't read, although it may be a running task. A disk that
/// fails can hide thousands, so only the first is named.
#[derive(Default)]
struct Unread {
    first: Option<String>,
    others: usize,
}

impl Unread {
    fn add(&mut self, what: &str, error: &std::io::Error) {
        if self.first.is_none() {
            self.first = Some(format!("{what}: {error}"));
        } else {
            self.others += 1;
        }
    }

    fn extend(&mut self, other: Self) {
        self.others += other.others;
        if other.first.is_some() {
            if self.first.is_none() {
                self.first = other.first;
            } else {
                self.others += 1;
            }
        }
    }

    fn errors(&self) -> Vec<String> {
        let others = match self.others {
            0 => String::new(),
            others => format!(" (and {others} more)"),
        };
        self.first
            .iter()
            .map(|first| format!("{UNFINISHED_CHECK} {first}{others}"))
            .collect()
    }
}

static SCANS: Mutex<Option<HashMap<PathBuf, Arc<SavedTaskScan>>>> = Mutex::new(None);

struct SavedTaskScan {
    storage_root: PathBuf,
    // Never held during file I/O.
    state: Mutex<ScanState>,
    changed: Condvar,
    /// Held by the thread that writes the file. No call waits for it.
    writing: Mutex<()>,
    #[cfg(test)]
    records_read: AtomicUsize,
    /// A task whose record reads fail as on a broken disk.
    #[cfg(test)]
    unreadable: Mutex<Option<String>>,
}

enum Examined {
    /// The record says so, for good.
    Finished,
    /// This process saw the task end.
    Ended,
    /// Without a scope, gone, or damaged for good.
    Settled,
    Unfinished(ScopeKey),
    /// Look again in the next pass. The error says why the answer is unknown;
    /// without one the task certainly hasn't started its command.
    Open(Option<std::io::Error>),
}

fn numeric_id(task_id: &str) -> Option<u64> {
    u64::from_str_radix(task_id.strip_prefix("bash-")?, 16).ok()
}

/// The storage root and the harness folders below it that hold tasks, with
/// the first error that may have hidden one.
pub(super) fn saved_storage_dirs(storage_root: &Path) -> (Vec<PathBuf>, Option<std::io::Error>) {
    let mut harness_dirs = Vec::new();
    let mut failed = None;
    match fs::read_dir(storage_root) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) if entry.path().join("bash-tasks").is_dir() => {
                        harness_dirs.push(entry.path());
                    }
                    Ok(_) => {}
                    Err(error) => {
                        failed.get_or_insert(error);
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => failed = Some(error),
    }
    harness_dirs.sort();
    harness_dirs.insert(0, storage_root.to_path_buf());
    (harness_dirs, failed)
}

impl Visit {
    /// Whether a change after `looked_at` is certain to give the folder
    /// another modification time.
    fn settles(&self) -> bool {
        self.modified
            .checked_add(MODIFIED_SETTLES)
            .is_some_and(|settled| settled <= self.looked_at)
    }

    /// Whether the folder still is as it was when it was listed. A time that
    /// isn't in the past any more proves nothing: the clock was set back, so a
    /// later change may get the same time again.
    fn is_listed(&self, folder: &SessionFolder) -> bool {
        folder.listed == Some(self.modified) && self.settles()
    }
}

/// Whether a failed read says nothing about the task. A record that is
/// damaged, or that this build or user may not read, stays that way; waiting
/// for it would make every later stop of any scope fail.
fn read_may_succeed_later(error: &std::io::Error) -> bool {
    error.kind() != std::io::ErrorKind::PermissionDenied
        && crate::persisted_format::UnsupportedPersistedFormat::from_io_error(error).is_none()
        && record_read_failed(error)
}

impl SavedTaskScan {
    fn for_storage(storage_root: &Path) -> Arc<Self> {
        let key = fs::canonicalize(storage_root).unwrap_or_else(|_| storage_root.to_path_buf());
        let mut scans = SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            scans
                .get_or_insert_with(HashMap::new)
                .entry(key)
                .or_insert_with(|| {
                    Arc::new(Self {
                        storage_root: storage_root.to_path_buf(),
                        state: Mutex::default(),
                        changed: Condvar::new(),
                        writing: Mutex::default(),
                        #[cfg(test)]
                        records_read: AtomicUsize::new(0),
                        #[cfg(test)]
                        unreadable: Mutex::default(),
                    })
                }),
        )
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ScanState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn start(self: &Arc<Self>) {
        let mut state = self.state();
        if state.started == 0 {
            state.wanted = state.wanted.max(1);
            self.ensure_running(&mut state, true);
        }
    }

    /// Wait until a pass that started after this call has finished. All calls
    /// waiting at the same time share that pass.
    fn refresh(self: &Arc<Self>, live: &[BgTaskRegistry], limit: Duration) -> Vec<String> {
        let mut state = self.state();
        let needed = state.started + 1;
        state.wanted = state.wanted.max(needed);
        state.live = live.to_vec();
        self.ensure_running(&mut state, false);
        state.waiting_calls += 1;
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, limit, |state| state.finished < needed)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.waiting_calls -= 1;
        if state.finished < needed {
            vec![UNFINISHED_CHECK.to_string()]
        } else {
            state.unread.errors()
        }
    }

    fn ensure_running(self: &Arc<Self>, state: &mut ScanState, background: bool) {
        if state.running {
            return;
        }
        let scan = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("aft-saved-tasks".into())
            .spawn(move || scan.run(background));
        match spawned {
            Ok(_) => state.running = true,
            Err(error) => crate::slog_warn!("saved task scan could not start: {error}"),
        }
    }

    fn run(self: Arc<Self>, background: bool) {
        // A panic loses the folders the pass was working on. The next pass
        // then reads every record again, instead of trusting half a result.
        struct Stopped<'a>(&'a SavedTaskScan);
        impl Drop for Stopped<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state();
                state.pass = None;
                state.running = false;
                drop(state);
                self.0.changed.notify_all();
            }
        }
        if background {
            lower_thread_priority();
        }
        let stopped = Stopped(&self);
        loop {
            let pass = {
                let mut state = self.state();
                if state.started >= state.wanted {
                    // Cleared under the lock that a new call uses to decide
                    // whether it must start a thread.
                    state.running = false;
                    break;
                }
                if background && state.started > 0 {
                    // The remaining passes have calls waiting for them.
                    state.running = false;
                    self.ensure_running(&mut state, false);
                    break;
                }
                state.started += 1;
                let pass = Arc::new(Pass {
                    number: state.started,
                    began: Instant::now(),
                    live: std::mem::take(&mut state.live),
                    work: Mutex::new(Work {
                        folders: std::mem::take(&mut state.folders),
                        ..Work::default()
                    }),
                });
                state.pass = Some(Arc::clone(&pass));
                pass
            };
            if pass.number == 1 {
                self.load(&pass);
            }
            self.examine_folders(&pass, background);
            self.finish(&pass);
        }
        std::mem::forget(stopped);
        self.save_if_due();
    }

    /// Start from what an earlier process saved. Its unfinished tasks can be
    /// stopped at once, because that reads their record again anyway.
    fn load(&self, pass: &Pass) {
        let saved = saved_task_file::read(&self.storage_root);
        let mut unfinished = HashMap::new();
        let mut folders = HashMap::new();
        for saved in saved {
            let path = saved.path(&self.storage_root);
            let mut open = saved.open;
            open.extend(saved.unfinished.iter().map(|(task_id, _)| task_id.clone()));
            if !saved.unfinished.is_empty() {
                unfinished.insert(path.clone(), saved.unfinished.into_iter().collect());
            }
            folders.insert(
                path,
                SessionFolder {
                    listed: saved.listed,
                    settled: saved.finished.into_iter().collect(),
                    open,
                    ..SessionFolder::default()
                },
            );
        }
        self.state().unfinished = unfinished;
        pass.work().folders = folders;
    }

    fn finish(&self, pass: &Pass) {
        let mut state = self.state();
        let work = std::mem::take(&mut *pass.work());
        state
            .unfinished
            .retain(|folder, _| work.folders.contains_key(folder));
        let unfinished: usize = state.unfinished.values().map(HashMap::len).sum();
        state.folders = work.folders;
        state.unread = work.unread;
        state.changed |= work.changed;
        state.pass = None;
        state.finished = pass.number;
        drop(state);
        self.changed.notify_all();
        if !work.damaged.is_empty() {
            crate::slog_warn!(
                "saved task scan: {} records could not be read and are not checked for running commands, for example {}",
                work.damaged.len(),
                work.damaged[0]
            );
        }
        if pass.number == 1 {
            crate::slog_info!(
                "saved task scan: sessions={} records={} unfinished={unfinished} elapsed_ms={}",
                work.sessions,
                work.read,
                pass.began.elapsed().as_millis()
            );
        }
    }

    fn save_if_due(&self) {
        let state = self.state();
        let due = state.changed && state.saved_at.is_none_or(|at| at.elapsed() >= SAVE_EVERY);
        drop(state);
        if due {
            self.save();
        }
    }

    /// Write down what is known now, also in the middle of a pass. A folder
    /// that isn't known yet, or that is being examined, is left out, so the
    /// next process reads it.
    fn save(&self) {
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let state = self.state();
            if state.pass.is_none() && !state.changed {
                return;
            }
        }
        self.prove_ended_tasks();
        let mut state = self.state();
        let folders: Vec<_> = state.with_folders(|folders, unfinished| {
            folders
                .iter()
                .filter_map(|(path, folder)| {
                    folder.to_save(&self.storage_root, path, unfinished.get(path))
                })
                .collect()
        });
        if folders.is_empty() {
            return;
        }
        state.changed = false;
        state.saved_at = Some(Instant::now());
        drop(state);
        if let Err(error) = saved_task_file::write(&self.storage_root, &folders) {
            self.state().changed = true;
            crate::slog_warn!("saved task scan: its result could not be saved: {error}");
        }
    }

    /// Read the records of tasks that ended in this process. Each is read once,
    /// while the disk cache still holds it, instead of after the next start.
    fn prove_ended_tasks(&self) {
        let ended: Vec<(PathBuf, String)> = self.state().with_folders(|folders, _| {
            folders
                .iter()
                .flat_map(|(path, folder)| {
                    let tasks = folder.ended.iter();
                    tasks.map(|task_id| (path.clone(), task_id.clone()))
                })
                .collect()
        });
        let proven: Vec<_> = ended
            .into_iter()
            .filter(|(path, task_id)| {
                self.read(path, task_id)
                    .is_ok_and(|metadata| metadata.is_terminal())
            })
            .collect();
        self.state().with_folders(|folders, _| {
            for (path, task_id) in &proven {
                if let Some(folder) = folders.get_mut(path) {
                    folder.ended.remove(task_id);
                }
            }
        });
    }

    /// Find the session folders this pass must look into. All others are as
    /// they were when an earlier pass finished with them.
    fn prepare(&self, pass: &Pass) -> std::io::Result<()> {
        let sessions = self.session_folders()?;
        let present: HashSet<&PathBuf> = sessions.iter().map(|visit| &visit.path).collect();
        let mut work = pass.work();
        let known = work.folders.len();
        work.folders.retain(|path, _| present.contains(path));
        work.changed |= work.folders.len() != known;
        work.sessions = sessions.len();
        work.waiting = sessions
            .into_iter()
            .rev()
            .filter(|visit| {
                work.folders
                    .get(&visit.path)
                    .is_none_or(|folder| !folder.open.is_empty() || !visit.is_listed(folder))
            })
            .collect();
        Ok(())
    }

    fn examine_folders(&self, pass: &Pass, background: bool) {
        if let Err(error) = self.prepare(pass) {
            pass.work()
                .unread
                .add(&self.storage_root.display().to_string(), &error);
            return;
        }
        let mut pace = Pace::new(self, background);
        #[cfg(test)]
        let folders = pass.work().waiting.len();
        loop {
            let (visit, mut folder) = {
                let mut work = pass.work();
                let Some(visit) = work.waiting.pop() else {
                    return;
                };
                let folder = work.folders.remove(&visit.path).unwrap_or_default();
                (visit, folder)
            };
            #[cfg(test)]
            {
                let before = folders - pass.work().waiting.len() - 1;
                test_gate::pass(&self.storage_root, before);
            }
            let mut found = Work::default();
            self.examine_folder(pass, &visit, &mut folder, &mut found, &mut pace);
            let mut work = pass.work();
            work.folders.insert(visit.path, folder);
            work.read += found.read;
            work.changed |= found.changed;
            work.damaged.append(&mut found.damaged);
            work.unread.extend(found.unread);
        }
    }

    /// Settle what can be settled in one session folder and note in `found`
    /// what the pass must report.
    fn examine_folder(
        &self,
        pass: &Pass,
        visit: &Visit,
        folder: &mut SessionFolder,
        found: &mut Work,
        pace: &mut Pace<'_>,
    ) {
        let path = &visit.path;
        pace.step();
        if !visit.is_listed(folder) {
            folder.listed = None;
            folder.unlistable = false;
            found.changed = true;
            match discover_task_ids(path) {
                Ok((ids, _invalid)) => {
                    self.list(path, folder, ids);
                    folder.listed = visit.settles().then_some(visit.modified);
                }
                Err(error) if read_may_succeed_later(&error) => {
                    found.unread.add(&path.display().to_string(), &error);
                }
                // It stays as it is; looking again needs a change.
                Err(error) => {
                    folder.listed = Some(visit.modified);
                    folder.unlistable = true;
                    if error.kind() != std::io::ErrorKind::NotFound {
                        found.damaged.push(format!("{}: {error}", path.display()));
                    }
                }
            }
        }
        for task_id in std::mem::take(&mut folder.open) {
            // A finished task stays registered until its files are
            // deleted, so this process's own tasks are never read here.
            // The small form exists only if the saved record agrees.
            let compact = pass
                .live
                .iter()
                .any(|registry| registry.compact_task(&task_id).is_some());
            let live_task = (!compact)
                .then(|| {
                    pass.live
                        .iter()
                        .find_map(|registry| registry.task(&task_id))
                })
                .flatten();
            let examined = match live_task {
                _ if compact => Examined::Finished,
                Some(task) if task.terminal_published.load(Ordering::Acquire) => Examined::Ended,
                Some(_) => Examined::Open(None),
                None => {
                    pace.step();
                    found.read += 1;
                    self.examine(path, &task_id, &mut found.damaged)
                }
            };
            let scope = match examined {
                Examined::Open(error) => {
                    if let Some(error) = error {
                        found.unread.add(&task_id, &error);
                    }
                    folder.open.push(task_id);
                    continue;
                }
                Examined::Unfinished(scope) => Some(scope),
                Examined::Settled => {
                    folder.unproven.insert(task_id.clone());
                    None
                }
                Examined::Ended => {
                    folder.ended.insert(task_id.clone());
                    None
                }
                Examined::Finished => None,
            };
            found.changed = true;
            folder.settled.extend(numeric_id(&task_id));
            let mut state = self.state();
            if let Some(scope) = scope {
                state
                    .unfinished
                    .entry(path.clone())
                    .or_default()
                    .insert(task_id, scope);
            } else if let Some(tasks) = state.unfinished.get_mut(path) {
                tasks.remove(&task_id);
            }
        }
    }

    /// Every session folder with its modification time and when that was read,
    /// most recently changed first: that is where running tasks are most
    /// likely, so a call that can't wait for the whole scan still stops them.
    fn session_folders(&self) -> std::io::Result<Vec<Visit>> {
        let mut sessions = Vec::new();
        let (storage_dirs, failed) = saved_storage_dirs(&self.storage_root);
        if let Some(error) = failed {
            return Err(error);
        }
        for storage_dir in storage_dirs {
            let entries = match fs::read_dir(storage_dir.join("bash-tasks")) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                let looked_at = SystemTime::now();
                let path = entry.path();
                match fs::metadata(&path) {
                    Ok(metadata) if metadata.is_dir() => {
                        sessions.push(Visit {
                            path,
                            modified: metadata.modified()?,
                            looked_at,
                        });
                    }
                    Ok(_) => {}
                    Err(error) if read_may_succeed_later(&error) => return Err(error),
                    Err(_) => {}
                }
            }
        }
        sessions.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(sessions)
    }

    /// Take over a fresh listing of a session folder, forgetting tasks whose
    /// files are gone.
    fn list(&self, path: &Path, folder: &mut SessionFolder, ids: Vec<String>) {
        if let Some(tasks) = self.state().unfinished.get_mut(path) {
            tasks.retain(|task_id, _| ids.binary_search(task_id).is_ok());
        }
        for tasks in [&mut folder.unproven, &mut folder.ended] {
            tasks.retain(|task_id| ids.binary_search(task_id).is_ok());
        }
        let mut settled = HashSet::new();
        folder.open.clear();
        for task_id in ids {
            match numeric_id(&task_id).filter(|id| folder.settled.contains(id)) {
                Some(id) => {
                    settled.insert(id);
                }
                None => folder.open.push(task_id),
            }
        }
        folder.settled = settled;
    }

    fn read(&self, session_dir: &Path, task_id: &str) -> std::io::Result<PersistedTask> {
        #[cfg(test)]
        {
            self.records_read.fetch_add(1, Ordering::SeqCst);
            if self.unreadable.lock().unwrap().as_deref() == Some(task_id) {
                return Err(std::io::Error::other("input/output error"));
            }
        }
        resolve_uninitialized_task_layout(session_dir, task_id).and_then(|task| read_task_at(&task))
    }

    fn examine(&self, session_dir: &Path, task_id: &str, damaged: &mut Vec<String>) -> Examined {
        match self.read(session_dir, task_id) {
            Ok(metadata) if metadata.is_terminal() => Examined::Finished,
            Ok(metadata) => match metadata.lifecycle_scope() {
                Some(scope) => Examined::Unfinished(ScopeKey::from_stamp(scope)),
                None => Examined::Settled,
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // The record is written before the command starts.
                if uninitialized_layout_is_recent(session_dir, task_id, LAUNCH_GRACE)
                    .unwrap_or(false)
                {
                    Examined::Open(None)
                } else {
                    Examined::Settled
                }
            }
            Err(error) if read_may_succeed_later(&error) => Examined::Open(Some(error)),
            Err(error) => {
                damaged.push(format!("{}: {error}", session_dir.join(task_id).display()));
                Examined::Settled
            }
        }
    }

    /// The listed tasks of `scope` that still are unfinished and that no
    /// registry in `live` holds, read again now and grouped by the storage
    /// folder they are saved in.
    fn unfinished_tasks(
        &self,
        scope: &ScopeStamp,
        live: &[BgTaskRegistry],
        errors: &mut Vec<String>,
    ) -> BTreeMap<PathBuf, Vec<PersistedTask>> {
        let key = ScopeKey::from_stamp(scope);
        let mut listed: Vec<(PathBuf, String)> = self
            .state()
            .unfinished
            .iter()
            .flat_map(|(folder, tasks)| {
                tasks
                    .iter()
                    .filter(|(_, own)| **own == key)
                    .map(|(task_id, _)| (folder.clone(), task_id.clone()))
            })
            .collect();
        listed.sort();
        let mut unfinished = BTreeMap::<PathBuf, Vec<PersistedTask>>::new();
        for (session_dir, task_id) in listed {
            if live.iter().any(|registry| registry.holds_task(&task_id)) {
                continue;
            }
            let over = match self.read(&session_dir, &task_id) {
                Ok(metadata) if metadata.is_terminal() => true,
                Ok(metadata)
                    if metadata
                        .lifecycle_scope()
                        .map(ScopeKey::from_stamp)
                        .as_ref()
                        != Some(&key) =>
                {
                    false
                }
                Ok(metadata) => {
                    if let Some(storage_dir) = session_dir.parent().and_then(Path::parent) {
                        unfinished
                            .entry(storage_dir.to_path_buf())
                            .or_default()
                            .push(metadata);
                    }
                    false
                }
                Err(error) => {
                    let gone = !session_dir.join(&task_id).exists()
                        && !session_dir.join(format!("{task_id}.json")).exists();
                    if !gone {
                        errors.push(format!(
                            "{task_id}: saved task could not be recovered: {error}"
                        ));
                    }
                    gone
                }
            };
            if over {
                let mut state = self.state();
                if let Some(tasks) = state.unfinished.get_mut(&session_dir) {
                    tasks.remove(&task_id);
                    state.changed = true;
                }
            }
        }
        unfinished
    }
}

/// Rests between the steps of the start scan, unless a call waits for it.
struct Pace<'a> {
    scan: &'a SavedTaskScan,
    background: bool,
    steps: usize,
    since: Instant,
}

impl<'a> Pace<'a> {
    fn new(scan: &'a SavedTaskScan, background: bool) -> Self {
        Self {
            scan,
            background,
            steps: 0,
            since: Instant::now(),
        }
    }

    fn step(&mut self) {
        if !self.background {
            return;
        }
        self.steps += 1;
        if self.steps < STEP {
            return;
        }
        if self.scan.state().waiting_calls == 0 {
            std::thread::sleep(self.since.elapsed().min(MAX_REST));
        }
        self.steps = 0;
        self.since = Instant::now();
    }
}

#[cfg(target_os = "macos")]
fn lower_thread_priority() {
    // Utility keeps disk reads unthrottled, because a call can start to wait
    // for this scan at any time.
    // SAFETY: Sets the scheduling class of the calling thread only.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
}

#[cfg(target_os = "linux")]
fn lower_thread_priority() {
    // SAFETY: Linux nice applies to the calling thread, not the process.
    unsafe { libc::nice(5) };
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn lower_thread_priority() {}

impl BgTaskRegistry {
    /// Start looking for saved tasks under `storage_root` that may still run
    /// for a scope. Returns at once; a thread of its own does the reading, at
    /// low priority and in small steps.
    pub fn start_saved_task_scan(storage_root: &Path) {
        SavedTaskScan::for_storage(storage_root).start();
    }

    /// Save what the scan of `storage_root` knows, so that the next process
    /// needn't read it again. Returns at once; a thread of its own does the
    /// writing. If the process ends first, the next one reads more.
    pub fn save_saved_task_scan(storage_root: &Path) {
        let storage_root = storage_root.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("aft-saved-tasks".into())
            .spawn(move || SavedTaskScan::for_storage(&storage_root).save());
        if let Err(error) = spawned {
            crate::slog_warn!("saved task scan: its result could not be saved: {error}");
        }
    }

    /// Recover this scope's unfinished saved tasks from projects that have not
    /// replayed them. The caller saves the scope's pause on each task before
    /// starting any recovered remote workers, then detaches the private
    /// registries.
    ///
    /// An error means a saved task of the scope may still run: it names the
    /// task that could not be recovered, or says that the check of the saved
    /// tasks isn't finished. That check goes on, so a repeated call can
    /// succeed. The duration is the time spent waiting for it.
    pub fn recover_saved_scope_tasks(
        storage_root: &Path,
        scope: &ScopeStamp,
        live: &[BgTaskRegistry],
    ) -> (Vec<BgTaskRegistry>, Vec<String>, Duration) {
        Self::recover_saved_scope_tasks_within(storage_root, scope, live, SCAN_WAIT)
    }

    fn recover_saved_scope_tasks_within(
        storage_root: &Path,
        scope: &ScopeStamp,
        live: &[BgTaskRegistry],
        limit: Duration,
    ) -> (Vec<BgTaskRegistry>, Vec<String>, Duration) {
        let scan = SavedTaskScan::for_storage(storage_root);
        let began = Instant::now();
        let mut errors = scan.refresh(live, limit);
        let waited = began.elapsed();
        let mut unfinished = scan.unfinished_tasks(scope, live, &mut errors);
        let (recovered, failed) = Self::recover_saved_stop_tasks(
            storage_root,
            unfinished.keys().cloned().collect(),
            live,
            |dir| unfinished.remove(dir).unwrap_or_default(),
            |_| false,
        );
        errors.extend(failed.into_iter().map(|(entry, error)| {
            format!("{}: saved task could not be recovered: {error}", entry.id)
        }));
        (recovered, errors, waited)
    }
}

/// Lets a test hold a scan before a given session folder of a pass.
#[cfg(test)]
mod test_gate {
    use super::*;
    use std::sync::mpsc::{channel, Receiver, Sender};

    type Gate = (usize, Sender<()>, Receiver<()>);

    static GATES: Mutex<Vec<(PathBuf, Gate)>> = Mutex::new(Vec::new());

    pub(super) fn hold(storage_root: &Path, before_folder: usize) -> (Receiver<()>, Sender<()>) {
        let (reached, held) = channel();
        let (release, released) = channel();
        GATES.lock().unwrap().push((
            storage_root.to_path_buf(),
            (before_folder, reached, released),
        ));
        (held, release)
    }

    pub(super) fn pass(storage_root: &Path, folder: usize) {
        let gate = {
            let mut gates = GATES.lock().unwrap();
            gates
                .iter()
                .position(|(root, (before, ..))| root == storage_root && *before == folder)
                .map(|index| gates.remove(index).1)
        };
        if let Some((_, reached, released)) = gate {
            let _ = reached.send(());
            let _ = released.recv();
        }
    }
}

#[cfg(test)]
#[path = "saved_task_scan_tests.rs"]
mod tests;
