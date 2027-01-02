use std::collections::{HashMap, HashSet, VecDeque};
use std::time::SystemTime;

use aft_base::native_stat::NativeStat;
use aft_documents::list_storage::Publication;
use aft_documents::Format;

use super::{ClearOnDrop, DataCheckout, Pool, Work};
use crate::data_layer::host::IndexHost;
use crate::data_layer::text_scope::ViewScope;
#[cfg(windows)]
use crate::document_list::DocumentSnapshot;
use crate::document_list::{document_limit, source, DocumentList};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) mod scans;

#[cfg(test)]
mod tests;

const REQUEST: &str = "data-layer-document-fill";
const SLICE_FILES: usize = 32;
const CHECKPOINT_FILES: usize = 256;
const CHECKPOINT_AGE: Duration = Duration::from_secs(60);
const EXIT_WAIT: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct Fill {
    running: Arc<AtomicBool>,
    state: parking_lot::Mutex<State>,
    slice: parking_lot::Mutex<()>,
    checkpoint_requested: AtomicBool,
    #[cfg(windows)]
    foreground: parking_lot::Mutex<Foreground>,
}

#[cfg(windows)]
#[derive(Default)]
struct Foreground {
    searches: usize,
    completed: u64,
    resume_at: Option<Instant>,
    wake: Option<crate::shared_timer::Timer>,
}

#[cfg(windows)]
impl Foreground {
    fn enter(&mut self) {
        self.searches += 1;
        self.wake = None;
    }

    fn leave(&mut self, now: Instant) -> bool {
        self.searches -= 1;
        if self.searches != 0 {
            return false;
        }
        self.completed += 1;
        self.resume_at = Some(now + Duration::from_secs(1));
        true
    }

    fn paused(&self, now: Instant) -> bool {
        self.searches != 0 || self.resume_at.is_some_and(|resume| now < resume)
    }
}

#[cfg(windows)]
pub(crate) struct DocumentSearch(Arc<Work>);

#[cfg(windows)]
impl Drop for DocumentSearch {
    fn drop(&mut self) {
        let last = self.0.documents.foreground.lock().leave(Instant::now());
        if last {
            let pending = {
                let state = self.0.documents.state.lock();
                state.settings.is_some()
                    && (state.dirty
                        || state.round.is_some()
                        || (state.scans.is_some() && !state.scans_waiting))
            };
            if pending {
                self.0.start_documents();
            }
        }
    }
}

impl Fill {
    #[cfg(test)]
    pub(super) fn idle_for_test(&self) -> bool {
        let state = self.state.lock();
        !self.running.load(Ordering::Acquire) && !state.dirty && state.round.is_none()
    }

    fn publish_outside_state<'a, T>(
        &'a self,
        state: parking_lot::MutexGuard<'a, State>,
        write: impl FnOnce() -> T,
    ) -> (parking_lot::MutexGuard<'a, State>, T) {
        drop(state);
        let result = write();
        (self.state.lock(), result)
    }
}

#[derive(Default)]
struct State {
    settings: Option<Arc<Settings>>,
    dirty: bool,
    round: Option<Round>,
    scans: Option<scans::Round>,
    scans_waiting: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Settings {
    pub(super) cache: PathBuf,
    pub(super) model_storage: PathBuf,
    pub(super) read_deny: Vec<PathBuf>,
    pub(super) scans: bool,
}

struct Round {
    remaining: VecDeque<(PathBuf, SystemTime)>,
    list: DocumentList,
    checkpoint: Checkpoint,
    started: Instant,
    total: usize,
    cloud: usize,
    excess: usize,
    scans: VecDeque<PathBuf>,
    #[cfg(windows)]
    foreground_completed: u64,
    #[cfg(windows)]
    foreground_saved: DocumentSnapshot,
}

impl Round {
    fn has_saved_text(&mut self, path: &std::path::Path, relative: &std::path::Path) -> bool {
        let Ok(stamp) = NativeStat::read(path) else {
            return false;
        };
        if has_saved_text(&self.list, relative, &stamp) {
            return true;
        }
        #[cfg(windows)]
        if let Some(identity) = self
            .foreground_saved
            .entry(relative)
            .filter(|entry| entry.matches(&stamp))
            .map(|entry| entry.identity(true))
            .filter(|identity| !identity.lacks_trigrams())
        {
            // Fold in only a member of this round that still has the stamp
            // saved by the search. Keep the entries that the fill had not yet written.
            self.list.insert(relative.to_path_buf(), stamp, identity);
            self.checkpoint.pending += 1;
            return true;
        }
        false
    }
}

fn has_saved_text(list: &DocumentList, relative: &std::path::Path, stamp: &NativeStat) -> bool {
    list.known(relative, stamp)
        .is_some_and(|identity| !identity.lacks_trigrams())
}

struct Checkpoint {
    pending: usize,
    attempted_at: Instant,
    failed: bool,
}

impl Checkpoint {
    fn new(now: Instant) -> Self {
        Self {
            pending: 0,
            attempted_at: now,
            failed: false,
        }
    }

    fn due(&self, entries: usize, now: Instant, force: bool) -> bool {
        self.pending != 0
            && (force
                || now.saturating_duration_since(self.attempted_at) >= CHECKPOINT_AGE
                || (!self.failed && self.pending >= CHECKPOINT_FILES.max(entries / 8)))
    }

    fn write(&mut self, list: &DocumentList, publication: Publication, now: Instant) {
        self.attempted_at = now;
        self.failed = match list.publish_reserved(&publication) {
            Ok(()) => {
                self.pending = 0;
                false
            }
            Err(error) => {
                tracing::debug!(%error, "the list of documents couldn't be saved");
                true
            }
        };
    }
}

impl DataCheckout {
    #[cfg(windows)]
    pub(crate) fn prioritize_document_search(&self) -> DocumentSearch {
        self.work.documents.foreground.lock().enter();
        DocumentSearch(Arc::clone(&self.work))
    }

    /// Save a project's partial document list when its last session closes,
    /// without waiting on the reader or writing from the route dispatch thread.
    #[doc(hidden)]
    pub fn checkpoint_documents_in_background(&self) {
        if !self.work.documents.running.load(Ordering::Acquire) {
            let state = self.work.documents.state.lock();
            if state.round.is_none() && state.scans.is_none() {
                return;
            }
        }
        if self
            .work
            .documents
            .checkpoint_requested
            .swap(true, Ordering::AcqRel)
        {
            return;
        }
        let work = self.work.clone();
        if std::thread::Builder::new()
            .name("document-checkpoint".into())
            .spawn(move || work.checkpoint_parked_documents(work.documents.slice.lock()))
            .is_err()
        {
            self.work
                .documents
                .checkpoint_requested
                .store(false, Ordering::Release);
        }
    }

    /// Start saving a project's partial document list at AFT's end. A document
    /// that is being read can take twenty seconds, and a stalled volume can hold
    /// the write for good, so this waits for neither. Pass what it returns to
    /// [`Self::wait_for_document_lists`], once for all projects.
    #[doc(hidden)]
    pub fn checkpoint_documents_on_exit(&self) -> Option<Receiver<()>> {
        self.work.stopped.store(true, Ordering::Release);
        let documents = &self.work.documents;
        if !documents.running.load(Ordering::Acquire) {
            let state = documents.state.lock();
            if state.round.is_none() && state.scans.is_none() {
                return None;
            }
        }
        documents
            .checkpoint_requested
            .store(true, Ordering::Release);
        let work = self.work.clone();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("document-checkpoint".into())
            .spawn(move || {
                if let Some(slice) = work.documents.slice.try_lock_for(EXIT_WAIT) {
                    work.checkpoint_parked_documents(slice);
                }
                drop(done);
            })
            .ok()?;
        Some(finished)
    }

    /// Give all projects' lists the same half second. What isn't written by then
    /// costs the next start at most a minute's files again.
    #[doc(hidden)]
    pub fn wait_for_document_lists(lists: Vec<Receiver<()>>) {
        let until = Instant::now() + EXIT_WAIT;
        for list in lists {
            let _ = list.recv_timeout(until.saturating_duration_since(Instant::now()));
        }
    }

    pub(super) fn configure_documents(&self, ctx: &dyn IndexHost) {
        let text = self.checkout().planes().text;
        let plain = text && aft_base::git_probe::repository_absence_confirmed(self.root());
        self.configure_document_vectors(ctx, plain);
        if !text {
            let mut state = self.work.documents.state.lock();
            *state = State::default();
            return;
        }
        if !self.configure_document_text(Settings {
            cache: ctx.cache_dir(),
            model_storage: ctx.storage_dir(),
            read_deny: ctx.config().sandbox.read_deny.clone(),
            scans: aft_documents::SCANS_SUPPORTED && ctx.config().documents_scans,
        }) {
            self.work.start_document_vectors(false);
        }
    }

    /// Whether the background reader has `documents.scans` on.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn reads_scans_for_test(&self) -> bool {
        let state = self.work.documents.state.lock();
        state
            .settings
            .as_ref()
            .is_some_and(|settings| settings.scans)
    }

    pub(super) fn configure_document_text(&self, settings: Settings) -> bool {
        let mut state = self.work.documents.state.lock();
        let changed = state.settings.as_deref() != Some(&settings);
        if changed {
            state.settings = Some(Arc::new(settings));
            state.round = None;
            state.scans = None;
            state.dirty = true;
        }
        let pending = state.dirty || state.round.is_some();
        drop(state);
        if changed {
            let work = Arc::downgrade(&self.work);
            self.checkout().set_document_fill(Arc::new(move || {
                if let Some(work) = work.upgrade() {
                    work.documents_changed();
                }
            }));
        }
        if pending {
            self.work.start_documents();
        }
        pending || self.work.documents.running.load(Ordering::Acquire)
    }
}

impl Work {
    fn checkpoint_parked_documents(&self, _slice: parking_lot::MutexGuard<'_, ()>) {
        let mut state = self.documents.state.lock();
        if let Some(settings) = state.settings.clone() {
            let mut round = state.round.take();
            let mut scans = state.scans.take();
            let list = round
                .as_mut()
                .map(|round| (&round.list, &mut round.checkpoint))
                .or_else(|| {
                    scans
                        .as_mut()
                        .map(|round| (&round.list, &mut round.checkpoint))
                });
            if let Some((list, checkpoint)) = list.filter(|(_, entry)| entry.pending != 0) {
                let publication = Publication::reserve(&settings.cache, self.checkout.root());
                (state, ()) = self.documents.publish_outside_state(state, || {
                    checkpoint.write(list, publication, Instant::now());
                });
            }
            if state
                .settings
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &settings))
            {
                state.round = round;
                state.scans = scans;
            }
        }
        self.documents
            .checkpoint_requested
            .store(false, Ordering::Release);
    }

    pub(super) fn documents_changed(self: &Arc<Self>) {
        {
            let mut state = self.documents.state.lock();
            if state.settings.is_none() {
                return;
            }
            state.dirty = true;
        }
        self.start_documents();
    }

    fn start_documents(self: &Arc<Self>) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        #[cfg(windows)]
        if self.park_for_document_search() {
            return;
        }
        if self.documents.running.swap(true, Ordering::AcqRel) {
            return;
        }
        let flag = ClearOnDrop(Arc::clone(&self.documents.running));
        let work = Arc::clone(self);
        self.runner.run_deferred(REQUEST, Pool::Documents, move || {
            let slice = work.documents.slice.lock();
            if work.documents_stopped() {
                return;
            }
            #[cfg(windows)]
            if work.documents_fill_paused() {
                drop(slice);
                drop(flag);
                work.start_documents();
                return;
            }
            let fill_text = {
                let state = work.documents.state.lock();
                state.dirty || state.round.is_some()
            };
            let ran = if fill_text {
                work.document_round()
            } else {
                work.scan_round()
            };
            drop(slice);
            drop(flag);
            let more = {
                let state = work.documents.state.lock();
                state.settings.is_some()
                    && (state.dirty
                        || (ran
                            && (state.round.is_some()
                                || (state.scans.is_some() && !state.scans_waiting))))
            };
            if more {
                work.start_documents();
            } else {
                // Only a finished round changed what the vectors are made of. A
                // recognition that waits for its turn comes by every two seconds.
                work.start_document_vectors(ran);
            }
        });
    }

    pub(super) fn documents_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || crate::executor::current_job_cancelled()
    }

    /// The project is closing, so what was read must be saved now, also during
    /// a search.
    pub(super) fn documents_must_save(&self) -> bool {
        self.documents_stopped() || self.documents.checkpoint_requested.load(Ordering::Acquire)
    }

    pub(super) fn documents_fill_paused(&self) -> bool {
        #[cfg(windows)]
        return self.documents.foreground.lock().paused(Instant::now());
        #[cfg(not(windows))]
        false
    }

    #[cfg(windows)]
    fn park_for_document_search(self: &Arc<Self>) -> bool {
        let mut foreground = self.documents.foreground.lock();
        if foreground.searches != 0 {
            // The last search releases the pause even if it is cancelled.
            return true;
        }
        let Some(resume) = foreground.resume_at.filter(|at| Instant::now() < *at) else {
            return false;
        };
        if foreground.wake.is_none() {
            let completed = foreground.completed;
            foreground.wake = self.checkout_retry_timer(resume, move |work| {
                {
                    let mut foreground = work.documents.foreground.lock();
                    if foreground.completed != completed || foreground.searches != 0 {
                        return;
                    }
                    foreground.wake = None;
                }
                work.start_documents();
            });
            if foreground.wake.is_none() {
                // Keep filling if the shared timer cannot provide a wake-up.
                foreground.resume_at = None;
                return false;
            }
        }
        true
    }

    fn document_round(&self) -> bool {
        let (settings, round) = {
            let mut state = self.documents.state.lock();
            let Some(settings) = state.settings.clone() else {
                return false;
            };
            let dirty = std::mem::take(&mut state.dirty);
            if dirty {
                state.scans = None;
            }
            let round = state.round.take().filter(|_| !dirty);
            (settings, round)
        };
        let root = self.checkout.root();
        let _deny = crate::data_layer::read_fence::read_deny_guard(
            &settings.read_deny,
            &aft_base::read_deny::home_folder(),
        );
        let _own = aft_base::project_content::work_for_project(root);
        let Some(mut round) = round.or_else(|| self.survey_documents(&settings)) else {
            return false;
        };
        #[cfg(windows)]
        {
            let completed = self.documents.foreground.lock().completed;
            if completed != round.foreground_completed {
                round.foreground_saved = DocumentSnapshot::load(&settings.cache, root);
                round.foreground_completed = completed;
            }
        }
        let current = |state: &State| {
            state
                .settings
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &settings))
        };
        for _ in 0..SLICE_FILES {
            let mut state = self.documents.state.lock();
            if !current(&state) {
                return false;
            }
            let closing = self.documents_stopped()
                || self.documents.checkpoint_requested.load(Ordering::Acquire);
            if closing || round.remaining.is_empty() || self.documents_fill_paused() {
                break;
            }
            let now = Instant::now();
            if round.checkpoint.due(round.list.len(), now, false) {
                let publication = Publication::reserve(&settings.cache, root);
                (state, ()) = self.documents.publish_outside_state(state, || {
                    round.checkpoint.write(&round.list, publication, now);
                });
                if !current(&state) {
                    return false;
                }
            }
            if self.documents_fill_paused() {
                break;
            }
            // Taken before the lock is released: new settings drop the queue.
            let next = round.remaining.pop_front();
            drop(state);
            let Some((path, modified)) = next else {
                break;
            };
            if aft_base::read_deny::holds_target(&path) {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            if let Err(error) = aft_base::cloud_files::require_local(&path) {
                round.cloud += usize::from(aft_base::cloud_files::is_cloud_only_error(&error));
                round.checkpoint.pending += usize::from(round.list.remove(relative));
                continue;
            }
            if round.has_saved_text(&path, relative) {
                continue;
            }
            let removed = round.list.remove(relative);
            round.checkpoint.pending += usize::from(removed);
            let deadline = Instant::now() + Duration::from_secs(21);
            let Ok(open) = source::OpenDocument::open_search(&path, deadline) else {
                continue;
            };
            let stamp = open.stamp.clone();
            let Ok(input) = open.prepare(&path, &settings.cache, deadline) else {
                continue;
            };
            // The settings can close the file while it is opened.
            if !current(&self.documents.state.lock()) {
                return false;
            }
            if self.documents_stopped()
                || self.documents.checkpoint_requested.load(Ordering::Acquire)
            {
                round.remaining.push_front((path, modified));
                break;
            }
            let identity = input.extract(&settings.cache, deadline);
            if let Some((stamp, identity)) = stamp.zip(identity) {
                round.list.insert(relative.to_path_buf(), stamp, identity);
                round.checkpoint.pending += usize::from(!removed);
            }
        }
        let mut state = self.documents.state.lock();
        if !current(&state) {
            return true;
        }
        if self.documents_fill_paused() && !self.documents_must_save() {
            state.round = Some(round);
            return true;
        }
        let done = round.remaining.is_empty();
        let force = done
            || state.dirty
            || self.documents_stopped()
            || self.documents.checkpoint_requested.load(Ordering::Acquire);
        let now = Instant::now();
        if round.checkpoint.due(round.list.len(), now, force) {
            let publication = Publication::reserve(&settings.cache, root);
            (state, ()) = self.documents.publish_outside_state(state, || {
                round.checkpoint.write(&round.list, publication, now);
            });
            if !current(&state) {
                return true;
            }
        }
        if done {
            tracing::info!(
                root = %root.display(),
                candidates = round.total,
                cloud_only = round.cloud,
                over_limit = round.excess,
                ms = round.started.elapsed().as_millis() as u64,
                "the text of documents is ready"
            );
            if !round.scans.is_empty() {
                state.scans = Some(scans::Round {
                    remaining: round.scans,
                    list: round.list,
                    checkpoint: Checkpoint::new(now),
                });
            }
        } else {
            state.round = Some(round);
        }
        true
    }

    fn survey_documents(&self, settings: &Settings) -> Option<Round> {
        let root = self.checkout.root();
        let plain = crate::grep_executor::documents::is_plain(root);
        let view = self.checkout.view()?;
        let scope = ViewScope::for_documents(view, root, settings.scans)?;
        let mut files = Vec::new();
        let mut pictures = Vec::new();
        let mut photo_members = HashSet::new();
        let mut parents = HashMap::new();
        for (path, modified) in scope.document_rows(settings.scans) {
            let Some(format) = Format::candidate(&path, settings.scans) else {
                continue;
            };
            if format.is_picture() {
                if settings.scans
                    && plain
                    && !aft_base::read_deny::holds_target(&path)
                    && crate::document_plane::plain_parent(&path, &mut parents)
                {
                    if let Ok(relative) = path.strip_prefix(root) {
                        photo_members.insert(relative.to_path_buf());
                    }
                    if crate::document_plane::picture_can_fill(root, &path) {
                        pictures.push((path, modified));
                    }
                }
            } else if plain || format.is_mail() {
                files.push((path, modified));
            }
        }
        if !plain && files.is_empty() {
            return None;
        }
        files.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let admission_limit = document_limit();
        let excess = files.len().saturating_sub(admission_limit);
        files.truncate(admission_limit);
        let members: HashSet<_> = files
            .iter()
            .filter_map(|(path, _)| path.strip_prefix(root).ok())
            .collect();
        #[cfg(windows)]
        let foreground_completed = self.documents.foreground.lock().completed;
        let mut list = DocumentList::load(&settings.cache, root);
        let before = list.len();
        list.retain(|path| members.contains(path) || photo_members.contains(path));
        let started = Instant::now();
        let mut checkpoint = Checkpoint::new(started);
        checkpoint.pending = before - list.len();
        let mut scans: VecDeque<_> = if settings.scans {
            files
                .iter()
                .filter(|(path, _)| Format::from_name(path) == Some(Format::Pdf))
                .map(|(path, _)| path.to_owned())
                .collect()
        } else {
            VecDeque::new()
        };
        // Both phases keep newest-first order, but a photo never gets in
        // front of a scanned PDF page.
        pictures.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        pictures.truncate(scans::MAX_PICTURES);
        scans.extend(pictures.into_iter().map(|(path, _)| path));
        Some(Round {
            total: files.len(),
            remaining: files.into(),
            list,
            checkpoint,
            started,
            cloud: 0,
            excess,
            scans,
            #[cfg(windows)]
            foreground_completed,
            #[cfg(windows)]
            foreground_saved: DocumentSnapshot::default(),
        })
    }
}
