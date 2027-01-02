use std::collections::{HashMap, HashSet, VecDeque};
use std::time::SystemTime;

use aft_base::native_stat::NativeStat;
use aft_documents::list_storage::Publication;
use aft_documents::Format;

use super::{ClearOnDrop, DataCheckout, Pool, Work};
use crate::data_layer::host::IndexHost;
use crate::data_layer::text_scope::ViewScope;
use crate::document_list::{source, DocumentList, MAX_DOCUMENTS};

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) mod scans;

#[cfg(test)]
mod tests;

const REQUEST: &str = "data-layer-document-fill";
const SLICE_FILES: usize = 32;
const CHECKPOINT_FILES: usize = 256;

#[derive(Default)]
pub(super) struct Fill {
    running: Arc<AtomicBool>,
    state: parking_lot::Mutex<State>,
}

impl Fill {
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
    changed: bool,
    since_write: usize,
    started: Instant,
    total: usize,
    cloud: usize,
    excess: usize,
    scans: VecDeque<PathBuf>,
}

impl DataCheckout {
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
        if self.stopped.load(Ordering::Acquire)
            || self.documents.running.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let flag = ClearOnDrop(Arc::clone(&self.documents.running));
        let work = Arc::clone(self);
        self.runner.run_deferred(REQUEST, Pool::Documents, move || {
            if work.documents_stopped() {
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
        for _ in 0..SLICE_FILES {
            if self.documents_stopped()
                || self
                    .documents
                    .state
                    .lock()
                    .settings
                    .as_ref()
                    .is_none_or(|current| !Arc::ptr_eq(current, &settings))
            {
                return false;
            }
            let Some((path, _)) = round.remaining.pop_front() else {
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
                round.changed |= round.list.remove(relative);
                continue;
            }
            if NativeStat::read(&path)
                .ok()
                .and_then(|stamp| round.list.known(relative, &stamp))
                .is_some_and(|identity| !identity.lacks_trigrams())
            {
                continue;
            }
            round.changed |= round.list.remove(relative);
            let deadline = Instant::now() + Duration::from_secs(21);
            let Ok(open) = source::OpenDocument::open_search(&path, deadline) else {
                continue;
            };
            let stamp = open.stamp.clone();
            let Ok(input) = open.prepare(&path, &settings.cache, deadline) else {
                continue;
            };
            if self.documents_stopped() {
                return false;
            }
            let identity = input.extract(&settings.cache, deadline);
            if let Some((stamp, identity)) = stamp.zip(identity) {
                round.list.insert(relative.to_path_buf(), stamp, identity);
                round.changed = true;
                round.since_write += 1;
            }
        }
        let current = |state: &State| {
            state
                .settings
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &settings))
        };
        let mut state = self.documents.state.lock();
        if !current(&state) {
            return true;
        }
        let done = round.remaining.is_empty();
        if round.changed && (done || state.dirty || round.since_write >= CHECKPOINT_FILES) {
            let publication = Publication::reserve(&settings.cache, root);
            let result;
            (state, result) = self
                .documents
                .publish_outside_state(state, || round.list.publish_reserved(&publication));
            if let Err(error) = result {
                tracing::debug!(
                    root = %root.display(),
                    %error,
                    "the list of documents couldn't be saved"
                );
            }
            round.since_write = 0;
            round.changed = false;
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
                    since_write: 0,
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
        let excess = files.len().saturating_sub(MAX_DOCUMENTS);
        files.truncate(MAX_DOCUMENTS);
        let members: HashSet<_> = files
            .iter()
            .filter_map(|(path, _)| path.strip_prefix(root).ok())
            .collect();
        let mut list = DocumentList::load(&settings.cache, root);
        let changed = list.retain(|path| members.contains(path) || photo_members.contains(path));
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
            changed,
            since_write: 0,
            started: Instant::now(),
            cloud: 0,
            excess,
            scans,
        })
    }
}
