//! Fill document vectors from the current checkout's admitted, saved text.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use aft_base::native_stat::NativeStat;
use aft_documents::{passages, Format};
use aft_store::ids::Digest128;
use parking_lot::Mutex;

use super::{ClearOnDrop, DataCheckout, Pool, Work};
use crate::config::{DocumentMeaning, SearchConfig, SemanticBackendConfig};
use crate::data_layer::host::IndexHost;
use crate::data_layer::text_scope::ViewScope;
use crate::document_inference::{DocumentEmbedding, DocumentRanking, Unavailable};
use crate::document_list::{document_limit, source, DocumentIdentity, DocumentList};
use crate::document_plane::{
    self, DocumentVectors, PassageKey, PreparedFile, Store, PASSAGES_PER_FOLDER,
};

const FILES_PER_ROUND: usize = 256;
const RECHECK: Duration = Duration::from_secs(30);
const UNKNOWN_LIMIT: Duration = Duration::from_secs(10 * 60);
const DISK_CHECK: Duration = Duration::from_secs(60 * 60);
const BATCH_FAILED: &str = "document_embedding_failed";
const STORE_UNAVAILABLE: &str = "document_vector_store_unavailable";
const ON_BATTERY: &str = "on_battery";
const URGENT_DOCUMENTS: usize = 20;
const URGENT_WINDOW: Duration = Duration::from_secs(60 * 60);

#[cfg(test)]
#[path = "document_vectors/tests.rs"]
mod tests;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct DocumentProgress {
    pub ready: usize,
    pub total: usize,
    pub passages_over_limit: usize,
    pub bytes: u64,
    pub cause: Option<&'static str>,
    #[serde(skip)]
    pub download_bytes: Option<u64>,
}

#[derive(Default)]
pub(super) struct Fill {
    running: Arc<AtomicBool>,
    state: Mutex<State>,
    edits: Mutex<DocumentEdits>,
}

#[derive(Default)]
struct DocumentEdits {
    pending: std::collections::BTreeSet<Vec<u8>>,
    admitted: HashMap<PathBuf, Instant>,
}

impl Fill {
    pub(super) fn note_paths(&self, paths: &[Vec<u8>]) {
        if self.state.lock().settings.is_some() {
            self.edits.lock().pending.extend(paths.iter().cloned());
        }
    }
}

impl DocumentEdits {
    fn urgent<'a>(
        &mut self,
        paths: impl IntoIterator<Item = &'a Path>,
        root: &Path,
        now: Instant,
    ) -> HashSet<PathBuf> {
        self.admitted
            .retain(|_, at| now.duration_since(*at) < URGENT_WINDOW);
        let changed = std::mem::take(&mut self.pending);
        paths
            .into_iter()
            .filter_map(|path| {
                let just_changed = || {
                    !changed.is_empty()
                        && path
                            .strip_prefix(root)
                            .ok()
                            .and_then(|path| aft_store::scan::path_bytes(path).ok())
                            .is_some_and(|relative| {
                                super::super::vectors::path_was_changed(&changed, &relative)
                            })
                };
                if let Some(at) = self.admitted.get_mut(path) {
                    if just_changed() {
                        *at = now;
                    }
                    return Some(path.to_path_buf());
                }
                if self.admitted.len() == URGENT_DOCUMENTS || !just_changed() {
                    return None;
                }
                self.admitted.insert(path.to_path_buf(), now);
                Some(path.to_path_buf())
            })
            .collect()
    }
}

#[derive(Default)]
struct State {
    settings: Option<Arc<Settings>>,
    model: Option<Arc<Mutex<DocumentEmbedding>>>,
    model_key: Option<String>,
    table_epoch: Option<u64>,
    query: Option<Arc<Mutex<DocumentEmbedding>>>,
    ranking: Option<Arc<DocumentRanking>>,
    vectors: Option<Arc<DocumentVectors>>,
    progress: DocumentProgress,
    dirty: bool,
    round: Option<Round>,
    ready_files: Arc<HashMap<PathBuf, ReadyFile>>,
    probed_at: Option<Instant>,
    unknown_since: Option<Instant>,
    notes_ready: bool,
    checked_disk: Option<Instant>,
    retry: Option<crate::shared_timer::Timer>,
    battery_until: Option<Instant>,
    backoff: Option<(&'static str, Duration)>,
    waiting_for_code: bool,
    probing: bool,
}

impl State {
    fn fill_failed(&self) -> bool {
        matches!(self.progress.cause, Some(BATCH_FAILED | STORE_UNAVAILABLE))
    }

    fn needs_round(&self) -> bool {
        self.dirty || self.round.is_some() || self.fill_failed()
    }

    fn can_retry_round(&self) -> bool {
        self.model.is_some()
            && (self.progress.cause != Some(ON_BATTERY)
                || (self.battery_until.is_some() && !self.engine_paused()))
            && self.needs_round()
    }

    fn engine_paused(&self) -> bool {
        self.battery_until.is_some_and(|at| Instant::now() < at)
    }

    fn retry_after(&mut self) -> Duration {
        let Some(cause) = self.progress.cause else {
            self.backoff = None;
            return RECHECK;
        };
        let delay = match self.backoff {
            Some((old, delay)) if old == cause => (delay * 2).min(UNKNOWN_LIMIT),
            _ => RECHECK,
        };
        self.backoff = Some((cause, delay));
        delay
    }
}

#[derive(PartialEq, Eq)]
struct Settings {
    cache: PathBuf,
    semantic: SemanticBackendConfig,
    search: SearchConfig,
    checkout_retention: Duration,
    read_deny: Vec<PathBuf>,
    scans: bool,
}

struct Round {
    files: VecDeque<PathBuf>,
    urgent: HashSet<PathBuf>,
    priority: HashMap<PathBuf, usize>,
    total: usize,
    ready: usize,
    passages: usize,
    excess: usize,
    removals: Vec<(PathBuf, Option<PreparedFile>)>,
    prune_ready: bool,
}

impl Round {
    fn urgent_next(&self) -> bool {
        self.files
            .front()
            .is_some_and(|path| self.urgent.contains(path))
    }

    fn rewind(&mut self, files: Vec<PathBuf>, before: (usize, usize, usize)) {
        (self.ready, self.passages, self.excess) = before;
        for path in files.into_iter().rev() {
            self.files.push_front(path);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Revision {
    Note,
    /// The totals are those of a PDF with recognised pages. They grow with each
    /// page although the file stays the same.
    Document(Format, u32, [u8; Digest128::LEN], Option<passages::Totals>),
}

fn text_revision(identity: &DocumentIdentity, settings: &Settings) -> Option<Revision> {
    let DocumentIdentity::Document {
        format,
        version,
        content: Some(content),
        failure: None,
        ..
    } = identity
    else {
        return None;
    };
    if format.is_picture() && !settings.scans {
        return None;
    }
    let recognised = if settings.scans {
        identity
            .with_scan_metadata(&settings.cache)
            .and_then(|current| current.passage_totals())
    } else {
        None
    };
    Some(Revision::Document(*format, *version, *content, recognised))
}

#[derive(Clone)]
struct SourceProof {
    stamp: NativeStat,
    observed_ns: u128,
    revision: Revision,
}

impl SourceProof {
    fn new(stamp: NativeStat, revision: Revision) -> Option<Self> {
        let observed_ns = SystemTime::UNIX_EPOCH.elapsed().ok()?.as_nanos();
        stamp.reusable(&stamp, observed_ns).then_some(Self {
            stamp,
            observed_ns,
            revision,
        })
    }

    fn still_ready(
        &self,
        path: &Path,
        relative: &Path,
        list: &DocumentList,
        settings: &Settings,
    ) -> bool {
        if aft_base::cloud_files::require_local(path).is_err() {
            return false;
        }
        let Ok(current) = NativeStat::read(path) else {
            return false;
        };
        self.stamp.reusable(&current, self.observed_ns)
            && (self.revision == Revision::Note
                || list
                    .known(relative, &current)
                    .and_then(|identity| text_revision(identity, settings))
                    == Some(self.revision))
    }
}

#[derive(Clone)]
struct ReadyFile {
    proof: SourceProof,
    passages: usize,
    digest: Digest128,
}

struct SavedInputs {
    passages: Vec<(PassageKey, String)>,
    proof: Option<SourceProof>,
}

pub struct DocumentSearch {
    pub model: Arc<Mutex<DocumentEmbedding>>,
    pub ranking: Option<Arc<DocumentRanking>>,
    pub vectors: Arc<DocumentVectors>,
    settings: Arc<Settings>,
}

impl DataCheckout {
    #[doc(hidden)]
    pub fn refresh_document_policy(&self, ctx: &dyn IndexHost) {
        // The text reader keeps its own copy of the read rules and of
        // `documents.scans`, and a round that runs must stop on a change.
        self.configure_documents(ctx);
        self.work.start_document_vectors(false);
    }

    pub(super) fn configure_document_vectors(&self, ctx: &dyn IndexHost, plain: bool) {
        let config = ctx.config();
        let mut state = self.work.document_vectors.state.lock();
        if !plain
            || !self.checkout().planes().text
            || config.semantic.documents == DocumentMeaning::Off
        {
            *state = State::default();
            self.work.meaning.hold_notes.store(false, Ordering::Release);
            return;
        }
        let settings = Settings {
            cache: ctx.cache_dir(),
            semantic: config.semantic.clone(),
            search: config.search.clone(),
            checkout_retention: Duration::from_secs(u64::from(config.idle.checkout_hours) * 3600),
            read_deny: config.sandbox.read_deny.clone(),
            scans: aft_documents::SCANS_SUPPORTED && config.documents_scans,
        };
        if state.settings.as_deref() != Some(&settings) {
            *state = State {
                settings: Some(Arc::new(settings)),
                progress: DocumentProgress {
                    cause: Some("checking_document_model"),
                    ..DocumentProgress::default()
                },
                dirty: true,
                waiting_for_code: ctx.data_meaning_config().is_some()
                    && !self.work.meaning.filled(),
                ..State::default()
            };
            self.work.meaning.hold_notes.store(true, Ordering::Release);
        }
    }

    pub fn document_progress(&self) -> Option<DocumentProgress> {
        let state = self.work.document_vectors.state.lock();
        state.settings.as_ref().map(|_| state.progress)
    }

    pub fn document_model_ready(&self, mode: DocumentMeaning) -> bool {
        let state = self.work.document_vectors.state.lock();
        state
            .settings
            .as_ref()
            .is_some_and(|settings| settings.semantic.documents == mode)
            && state.notes_ready
    }

    pub fn keeps_notes_out_of_code_requests(&self) -> bool {
        self.work.meaning.hold_notes.load(Ordering::Acquire)
    }

    pub fn document_search(&self, mode: DocumentMeaning) -> Option<DocumentSearch> {
        let state = self.work.document_vectors.state.lock();
        if mode == DocumentMeaning::Off || state.settings.as_ref()?.semantic.documents != mode {
            return None;
        }
        Some(DocumentSearch {
            model: state.query.clone()?,
            ranking: state.ranking.clone(),
            vectors: state.vectors.clone()?,
            settings: state.settings.clone()?,
        })
    }

    pub fn document_send_guard(
        self: &Arc<Self>,
        search: &DocumentSearch,
    ) -> aft_base::read_deny::SendGuard {
        let work = Arc::clone(&self.work);
        let settings = Arc::clone(&search.settings);
        let deny = work.meaning.read_deny().now();
        aft_base::read_deny::send_only_while(move || {
            current(&work.document_vectors.state.lock(), &settings)
                && work.meaning.read_deny().is_still(deny.as_ref())
                && !work.documents_stopped()
        })
    }
}

impl Work {
    /// Ask only for model metadata before filling the code index. Send document
    /// passages after that index has yielded the embedding backend.
    pub(super) fn probe_document_model(self: &Arc<Self>, before_code_fill: bool) {
        let settings = {
            let mut state = self.document_vectors.state.lock();
            let Some(settings) = state.settings.clone() else {
                return;
            };
            if state.probing || state.probed_at.is_some_and(|last| last.elapsed() < RECHECK) {
                return;
            }
            state.probing = true;
            settings
        };
        let discovered = DocumentEmbedding::discover(&settings.semantic);
        let notes = if discovered
            .as_ref()
            .is_ok_and(DocumentEmbedding::uses_provider)
        {
            let mut local = settings.semantic.clone();
            local.documents = DocumentMeaning::OnDevice;
            DocumentEmbedding::discover(&local).map(|_| ())
        } else {
            discovered.as_ref().map(|_| ()).map_err(|error| *error)
        };
        let mut state = self.document_vectors.state.lock();
        if !current(&state, &settings) {
            return;
        }
        state.probing = false;
        state.probed_at = Some(Instant::now());
        if state.notes_ready != notes.is_ok() {
            state.notes_ready = notes.is_ok();
            state.dirty = true;
        }
        let skip_notes = match notes {
            Ok(()) => {
                state.unknown_since = None;
                true
            }
            Err(Unavailable::EngineMissing | Unavailable::ModelMissing { .. }) => {
                state.unknown_since = None;
                false
            }
            Err(_) => {
                state
                    .unknown_since
                    .get_or_insert_with(Instant::now)
                    .elapsed()
                    < UNKNOWN_LIMIT
            }
        };
        match discovered {
            Ok(model) => {
                let changed = state.model_key.as_deref() != Some(model.key());
                if changed {
                    state.dirty = true;
                    state.vectors = None;
                    state.ready_files = Arc::default();
                    state.battery_until = None;
                }
                // A restart can change the engine's model table epoch without changing
                // the vector format. Reconnect for queries but keep published rows.
                if changed || state.table_epoch != model.table_epoch() {
                    state.query = None;
                    state.ranking = None;
                }
                if model.waits_on_battery() || state.engine_paused() {
                    state.dirty |= state.fill_failed() && state.round.is_none();
                    state.progress.cause = Some(ON_BATTERY);
                } else if changed || !state.fill_failed() {
                    state.progress.cause = None;
                }
                state.progress.download_bytes = None;
                state.model_key = Some(model.key().to_owned());
                state.table_epoch = model.table_epoch();
                state.model = Some(Arc::new(Mutex::new(model)));
            }
            Err(error) => {
                // A failed probe does not tell us that a different model will
                // return. Keep the last fingerprint and its ready-file proofs.
                state.dirty |= state.model.is_some();
                state.model = None;
                state.table_epoch = None;
                state.query = None;
                state.ranking = None;
                state.vectors = None;
                state.progress.ready = 0;
                match error {
                    Unavailable::EngineMissing => {
                        state.progress.cause = Some("engine_not_installed");
                    }
                    Unavailable::ModelMissing { download_bytes } => {
                        state.progress.cause = Some("no_document_model");
                        state.progress.download_bytes = download_bytes;
                    }
                    _ => {
                        state.progress.cause = Some("document_engine_unavailable");
                    }
                }
            }
        };
        let previously_skipped = self.meaning.hold_notes.swap(skip_notes, Ordering::AcqRel);
        drop(state);
        if !before_code_fill && previously_skipped && !skip_notes {
            self.start_fill();
        }
    }

    pub(super) fn code_fill_yielded(self: &Arc<Self>) {
        self.document_vectors.state.lock().waiting_for_code = false;
        self.start_document_vectors(false);
    }

    pub(super) fn start_document_vectors(self: &Arc<Self>, dirty: bool) {
        {
            let mut state = self.document_vectors.state.lock();
            if state.settings.is_none() {
                return;
            }
            state.dirty |= dirty;
            if !state.needs_round()
                || (state.engine_paused()
                    && !state.dirty
                    && !state.round.as_ref().is_some_and(Round::urgent_next))
                || state.waiting_for_code
                || self.filling.load(Ordering::Acquire)
                || self.documents_stopped()
                || self.checkout.view().is_none()
                || self.document_vectors.running.swap(true, Ordering::AcqRel)
            {
                return;
            }
            state.retry.take();
        }
        let flag = ClearOnDrop(Arc::clone(&self.document_vectors.running));
        let work = Arc::clone(self);
        self.runner
            .run_deferred("data-layer-document-vectors", Pool::Documents, move || {
                let more = !work.documents_stopped() && work.document_vector_round();
                drop(flag);
                let new_change = {
                    let state = work.document_vectors.state.lock();
                    state.dirty && state.model.is_some() && !state.fill_failed()
                };
                if more || new_change {
                    work.start_document_vectors(false);
                } else if !work.documents_stopped() {
                    work.retry_document_vectors();
                }
                work.notify_status_change();
            });
    }

    fn retry_document_vectors(self: &Arc<Self>) {
        let mut state = self.document_vectors.state.lock();
        if state.settings.is_none() || state.retry.is_some() {
            return;
        }
        let now = Instant::now();
        let at = state
            .battery_until
            .filter(|at| *at > now)
            .unwrap_or_else(|| now + state.retry_after());
        state.retry = self.checkout_retry_timer(at, |work| {
            work.document_vectors.state.lock().retry.take();
            let work = Arc::clone(work);
            let run = Arc::clone(&work);
            work.runner
                .run_deferred("data-layer-document-model", Pool::Documents, move || {
                    if !run.documents_stopped() {
                        run.document_model_timer_turn();
                    }
                });
        });
    }

    fn document_model_timer_turn(self: &Arc<Self>) {
        let before = self.document_vectors.state.lock().progress;
        self.probe_document_model(false);
        let (fill, settings) = {
            let state = self.document_vectors.state.lock();
            (state.can_retry_round(), state.settings.clone())
        };
        if fill {
            self.start_document_vectors(false);
        } else {
            // After an engine restart, reconnect query handles without rescanning
            // the folder or reopening its published vector generation.
            if let Some(settings) = settings {
                self.prepare_document_query(&settings);
            }
            self.retry_document_vectors();
        }
        if self.document_vectors.state.lock().progress != before {
            self.notify_status_change();
        }
    }

    fn document_vector_round(self: &Arc<Self>) -> bool {
        self.probe_document_model(false);
        let (settings, model, mut round, notes, dirty, ready_files, engine_paused) = {
            let mut state = self.document_vectors.state.lock();
            let (Some(settings), Some(model)) = (state.settings.clone(), state.model.clone())
            else {
                return false;
            };
            let dirty = std::mem::take(&mut state.dirty);
            let round = state.round.take().filter(|_| !dirty);
            (
                settings,
                model,
                round,
                state.notes_ready,
                dirty,
                state.ready_files.clone(),
                state.engine_paused(),
            )
        };
        let mut model = model.lock();
        let root = self.checkout.root();
        if !crate::grep_executor::documents::is_plain(root) {
            return false;
        }
        let _own = aft_base::project_content::work_for_project(root);
        let live_deny = self.meaning.read_deny();
        let deny = live_deny.now();
        let _deny = crate::data_layer::read_fence::read_deny_guard(
            &settings.read_deny,
            &aft_base::read_deny::home_folder(),
        );
        let work = Arc::clone(self);
        let admitted = settings.clone();
        let _send = aft_base::read_deny::send_only_while(move || {
            current(&work.document_vectors.state.lock(), &admitted)
                && work.meaning.read_deny().is_still(deny.as_ref())
                && !work.documents_stopped()
        });
        let Ok(store) = Store::open(&settings.cache) else {
            self.document_vector_failure(&settings, round, dirty);
            return false;
        };
        let Ok(membership) = store.membership(root, model.key()) else {
            self.document_vector_failure(&settings, round, dirty);
            return false;
        };
        let legacy_paused = model.waits_on_battery();
        let paused = legacy_paused || engine_paused;
        let Some(mut round) = round
            .take()
            .or_else(|| self.survey_document_vectors(&membership, notes, settings.scans))
        else {
            return false;
        };
        let urgent = round.urgent_next();
        if paused && !urgent {
            // A published generation still answers queries while idle work waits.
            let ready = membership.ready_files();
            let view = store.vectors(membership).ok().flatten();
            drop(model);
            let mut state = self.document_vectors.state.lock();
            if current(&state, &settings) {
                state.vectors = view.map(Arc::new);
                state.progress.bytes = state.vectors.as_ref().map_or(0, |view| view.bytes());
                state.progress.total = round.total;
                state.progress.ready = ready.min(round.total);
                state.progress.cause = Some(ON_BATTERY);
                state.round = Some(round);
            }
            drop(state);
            self.prepare_document_query(&settings);
            return false;
        }
        {
            let mut state = self.document_vectors.state.lock();
            if current(&state, &settings) {
                state.progress.total = round.total;
            }
        }
        let Ok(known) = store.vectors(membership.clone()) else {
            self.document_vector_failure(&settings, Some(round), false);
            return false;
        };
        let list = DocumentList::load(&settings.cache, root);
        let mut inputs = Vec::<(PassageKey, String)>::new();
        let mut scheduled = HashSet::new();
        let mut updates = round.removals.clone();
        let mut awaiting = Vec::new();
        let mut collected_bytes = 0;
        let before = (round.ready, round.passages, round.excess);
        let mut visited = Vec::new();
        let mut ready_updates = Vec::new();
        for _ in 0..FILES_PER_ROUND {
            if self.documents_stopped() || !aft_base::read_deny::may_send() {
                return false;
            }
            // A batch must never mix recently edited files with idle inputs.
            if round.urgent_next() != urgent {
                break;
            }
            let Some(path) = round.files.pop_front() else {
                break;
            };
            visited.push(path.clone());
            let Some(relative) = path
                .strip_prefix(root)
                .ok()
                .filter(|path| path.to_str().is_some())
            else {
                continue;
            };
            let capacity = PASSAGES_PER_FOLDER - round.passages;
            if let Some(ready) = ready_files.get(relative).filter(|ready| {
                let admitted = capacity.min(ready.passages);
                admitted != 0
                    && ready.proof.still_ready(&path, relative, &list, &settings)
                    && membership
                        .cached_rows(relative, ready.digest, admitted)
                        .zip(known.as_ref())
                        .is_some_and(|(rows, view)| view.has_rows(rows))
            }) {
                let admitted = capacity.min(ready.passages);
                round.passages += admitted;
                round.excess += ready.passages - admitted;
                round.ready += 1;
                continue;
            }
            let deadline = Instant::now() + RECHECK;
            let Some(SavedInputs { passages, proof }) =
                saved_inputs(&path, relative, &settings, &list, deadline)
            else {
                // A failed read cannot establish that the saved membership is gone.
                ready_updates.push((relative.to_path_buf(), None));
                continue;
            };
            let all = passages.iter().map(|(key, _)| *key).collect::<Vec<_>>();
            let available = capacity.min(all.len());
            round.passages += available;
            round.excess += all.len() - available;
            let admitted = &all[..available];
            let member = PreparedFile::new(&all, admitted.to_vec());
            let missing = known
                .as_ref()
                .map_or_else(|| admitted.to_vec(), |view| view.missing(admitted));
            if missing.is_empty() {
                round.ready += usize::from(available != 0);
                ready_updates.push((
                    relative.to_path_buf(),
                    proof.filter(|_| available != 0).map(|proof| ReadyFile {
                        proof,
                        passages: all.len(),
                        digest: member.digest(),
                    }),
                ));
                if !membership.prepared(relative, &member) {
                    updates.push((relative.to_path_buf(), Some(member)));
                }
            } else {
                let needed: HashSet<_> = missing.iter().copied().collect();
                for (key, text) in passages.into_iter() {
                    if needed.contains(&key) && scheduled.insert(key) {
                        collected_bytes += text.len();
                        inputs.push((key, text));
                    }
                }
                let admitted = admitted.to_vec();
                awaiting.push((relative.to_path_buf(), all, admitted, missing, proof));
            }
            // A few very long books can otherwise turn a file-count round
            // into a large allocation on the lowest-priority worker.
            if collected_bytes >= 32 << 20 {
                break;
            }
        }
        let mut vectors = HashMap::new();
        let mut backend_failed = false;
        let mut battery_wait = None;
        for batch in inputs.chunks_mut(model.batch_size()) {
            if self.documents_stopped() || !aft_base::read_deny::may_send() {
                return false;
            }
            let texts = batch
                .iter_mut()
                .map(|(_, text)| std::mem::take(text))
                .collect();
            match model.batch_with_priority(settings.semantic.documents, texts, !urgent) {
                Ok(rows) if rows.len() == batch.len() => {
                    backend_failed |= rows.iter().any(Option::is_none);
                    vectors.extend(
                        batch
                            .iter()
                            .zip(rows)
                            .filter_map(|((key, _), row)| row.map(|vector| (*key, vector))),
                    );
                }
                Err(Unavailable::OnBattery { retry_after_ms }) => {
                    battery_wait = Some(Duration::from_millis(retry_after_ms));
                    break;
                }
                _ => {
                    backend_failed = true;
                    break;
                }
            }
        }
        for (path, all, admitted, missing, proof) in awaiting {
            let admitted_count = admitted.len();
            let stored: Vec<_> = admitted
                .into_iter()
                .filter(|key| !missing.contains(key) || vectors.contains_key(key))
                .collect();
            let ready = stored.len() == admitted_count;
            round.ready += usize::from(ready);
            if !stored.is_empty() {
                let member = PreparedFile::new(&all, stored);
                ready_updates.push((
                    path.clone(),
                    proof.filter(|_| ready).map(|proof| ReadyFile {
                        proof,
                        passages: all.len(),
                        digest: member.digest(),
                    }),
                ));
                updates.push((path, Some(member)));
            } else {
                ready_updates.push((path, None));
            }
        }
        if !aft_base::read_deny::may_send() {
            return false;
        }
        let retry = backend_failed || battery_wait.is_some();
        let done = round.files.is_empty() && !retry;
        let next = if !updates.is_empty() || (done && membership.visit_due()) {
            let Ok(saved) = store.publish(
                root,
                model.key(),
                updates,
                vectors,
                &round.priority,
                known.as_ref(),
            ) else {
                round.rewind(visited, before);
                self.document_vector_failure(&settings, Some(round), false);
                return false;
            };
            round.removals.clear();
            let Ok(view) = store.vectors(saved) else {
                round.rewind(visited, before);
                self.document_vector_failure(&settings, Some(round), false);
                return false;
            };
            view
        } else {
            known
        };
        drop(model);
        drop(ready_files);
        let mut state = self.document_vectors.state.lock();
        if !current(&state, &settings) {
            return false;
        }
        if let Some(wait) = battery_wait {
            self.log_battery_pause("documents", wait);
            state.battery_until = Some(Instant::now() + wait);
        } else if !engine_paused {
            state.battery_until = None;
        }
        let waiting_for_power = battery_wait.is_some() || (paused && !done && !round.urgent_next());
        let clean = done
            && !backend_failed
            && state
                .checked_disk
                .is_none_or(|last| last.elapsed() >= DISK_CHECK);
        if clean {
            state.checked_disk = Some(Instant::now());
        }
        state.vectors = next.map(Arc::new);
        state.progress = DocumentProgress {
            ready: round.ready,
            total: round.total,
            passages_over_limit: round.excess,
            bytes: state.vectors.as_ref().map_or(0, |view| view.bytes()),
            cause: if waiting_for_power {
                Some(ON_BATTERY)
            } else {
                backend_failed.then_some(BATCH_FAILED)
            },
            download_bytes: None,
        };
        let ready_files = Arc::make_mut(&mut state.ready_files);
        if round.prune_ready {
            ready_files.retain(|path, _| round.priority.contains_key(path));
            round.prune_ready = false;
        }
        for (path, ready) in ready_updates {
            if let Some(ready) = ready {
                ready_files.insert(path, ready);
            } else {
                ready_files.remove(&path);
            }
        }
        if retry {
            // Retry this slice against the newly published rows, without
            // throwing away the listing or repeating earlier slices.
            round.rewind(visited, before);
        } else {
            state.backoff = None;
        }
        state.round = (!done).then_some(round);
        drop(state);
        self.prepare_document_query(&settings);
        if clean {
            let _ = store.clean(settings.checkout_retention);
        }
        !done && !retry && !waiting_for_power
    }

    fn prepare_document_query(&self, settings: &Arc<Settings>) {
        let wanted = {
            let state = self.document_vectors.state.lock();
            current(&state, settings) && state.vectors.is_some() && state.query.is_none()
        };
        if wanted {
            let Ok(query) = DocumentEmbedding::discover(&settings.semantic) else {
                return;
            };
            let ranking = DocumentRanking::discover(
                &settings.semantic,
                &settings.search,
                Instant::now() + Duration::from_secs(3),
            );
            let mut state = self.document_vectors.state.lock();
            if current(&state, settings)
                && state
                    .vectors
                    .as_ref()
                    .is_some_and(|view| view.model_key() == query.key())
            {
                state.query = Some(Arc::new(Mutex::new(query)));
                state.ranking = ranking.map(Arc::new);
            }
        }
    }

    fn document_vector_failure(&self, settings: &Arc<Settings>, round: Option<Round>, dirty: bool) {
        let mut state = self.document_vectors.state.lock();
        if current(&state, settings) {
            state.progress.cause = Some(STORE_UNAVAILABLE);
            state.round = round;
            state.dirty |= dirty;
        }
    }

    fn survey_document_vectors(
        &self,
        old: &crate::document_plane::Membership,
        notes: bool,
        scans: bool,
    ) -> Option<Round> {
        let root = self.checkout.root();
        let view = self.checkout.view()?;
        let listing = ViewScope::of(view, root)?;
        let mut plain = HashMap::new();
        let is_picture =
            |path: &Path| Format::candidate(path, scans).is_some_and(Format::is_picture);
        let (pictures, documents): (Vec<_>, Vec<_>) = listing
            .listing_rows()
            .filter(|(path, _)| {
                (Format::candidate(path, scans).is_some()
                    || (notes && document_plane::is_note(path)))
                    && !crate::data_layer::read_fence::refuses(path)
                    && !aft_base::project_content::is_in_closed_cortexkit_data(path)
                    && document_plane::plain_parent(path, &mut plain)
            })
            .partition(|(path, _)| is_picture(path));
        // A picture that already has vectors keeps them, also when the cloud
        // has taken its file back.
        let kept: HashSet<_> = old.files().map(|path| root.join(path)).collect();
        let files = documents_before_pictures(
            documents,
            pictures,
            (document_limit(), super::documents::scans::MAX_PICTURES),
            |path| kept.contains(path) || document_plane::picture_can_fill(root, path),
        );
        let removals = old
            .files()
            .filter(|path| {
                let path = root.join(path);
                document_plane::gone_below(&path, root)
            })
            .map(|path| (path.to_path_buf(), None))
            .collect();
        let urgent = self.document_vectors.edits.lock().urgent(
            files.iter().map(|(path, _)| path.as_path()),
            root,
            Instant::now(),
        );
        Some(Round {
            total: files.len(),
            priority: files
                .iter()
                .enumerate()
                .filter_map(|(at, (path, _))| {
                    path.strip_prefix(root)
                        .ok()
                        .map(|path| (path.to_path_buf(), at))
                })
                .collect(),
            files: files
                .iter()
                .filter(|(path, _)| urgent.contains(path))
                .map(|(path, _)| path.clone())
                .chain(
                    files
                        .iter()
                        .filter(|(path, _)| !urgent.contains(path))
                        .map(|(path, _)| path.clone()),
                )
                .collect(),
            urgent,
            ready: 0,
            passages: 0,
            excess: 0,
            removals,
            prune_ready: true,
        })
    }
}

/// Newest first, and every document before the first picture: a folder with
/// thousands of photos must not take the places of its PDFs. Pictures are
/// checked only until their own limit is reached, because each check reads the
/// file's metadata.
fn documents_before_pictures<T: Ord>(
    mut documents: Vec<(PathBuf, T)>,
    mut pictures: Vec<(PathBuf, T)>,
    (all, most_pictures): (usize, usize),
    mut eligible: impl FnMut(&Path) -> bool,
) -> Vec<(PathBuf, T)> {
    for files in [&mut documents, &mut pictures] {
        files.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }
    documents.truncate(all);
    let places = most_pictures.min(all - documents.len());
    documents.extend(
        pictures
            .into_iter()
            .filter(|(path, _)| eligible(path))
            .take(places),
    );
    documents
}

fn current(state: &State, settings: &Arc<Settings>) -> bool {
    state
        .settings
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(active, settings))
}

fn saved_inputs(
    path: &Path,
    relative: &Path,
    settings: &Settings,
    list: &DocumentList,
    deadline: Instant,
) -> Option<SavedInputs> {
    let mut inputs = Vec::new();
    let mut collect = |passage: passages::Passage<'_>| {
        let text = document_plane::passage_input(path, &passage);
        inputs.push((PassageKey::of(&text), text));
        true
    };
    let proof = if document_plane::is_note(path) {
        let (text, stamp) = source::read_note_with_stamp(path, deadline).ok()?;
        passages::for_each_note(&text, &mut collect);
        stamp.and_then(|stamp| SourceProof::new(stamp, Revision::Note))
    } else {
        let opened = source::OpenDocument::open_search(path, deadline).ok()?;
        let stamp = opened.stamp?;
        let identity = list.known(relative, &stamp)?;
        // Before the text: a page that is recognised in between makes the saved
        // revision too old, and the file is read once more.
        let revision = text_revision(identity, settings);
        let source::Outcome::Text(text) = source::known(&settings.cache, identity, settings.scans)?
        else {
            return None;
        };
        passages::for_each(&text, &mut collect);
        revision.and_then(|revision| SourceProof::new(stamp, revision))
    };
    Some(SavedInputs {
        passages: inputs,
        proof,
    })
}
