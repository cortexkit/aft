//! Fill document vectors from the current checkout's admitted, saved text.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_documents::{passages, Format};
use parking_lot::Mutex;

use super::{ClearOnDrop, DataCheckout, Pool, Work};
use crate::config::{DocumentMeaning, SearchConfig, SemanticBackendConfig};
use crate::data_layer::host::IndexHost;
use crate::data_layer::text_scope::ViewScope;
use crate::document_inference::{DocumentEmbedding, DocumentRanking, Unavailable};
use crate::document_list::{source, DocumentList, MAX_DOCUMENTS};
use crate::document_plane::{
    self, DocumentVectors, PassageKey, PreparedFile, Store, PASSAGES_PER_FOLDER,
};

const FILES_PER_ROUND: usize = 256;
const RECHECK: Duration = Duration::from_secs(30);
const UNKNOWN_LIMIT: Duration = Duration::from_secs(10 * 60);
const DISK_CHECK: Duration = Duration::from_secs(60 * 60);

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
    probed_at: Option<Instant>,
    unknown_since: Option<Instant>,
    notes_ready: bool,
    checked_disk: Option<Instant>,
    retry: Option<crate::shared_timer::Timer>,
    waiting_for_code: bool,
    probing: bool,
}

#[derive(PartialEq, Eq)]
struct Settings {
    cache: PathBuf,
    semantic: SemanticBackendConfig,
    search: SearchConfig,
    checkout_retention: Duration,
    read_deny: Vec<PathBuf>,
}

struct Round {
    files: VecDeque<PathBuf>,
    priority: HashMap<PathBuf, usize>,
    total: usize,
    ready: usize,
    passages: usize,
    excess: usize,
    removals: Vec<(PathBuf, Option<PreparedFile>)>,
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
        self.configure_document_vectors(
            ctx,
            crate::grep_executor::documents::is_plain(self.root()),
        );
        self.work.start_document_vectors(true);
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
                }
                // A restart can change the engine's model table epoch without changing
                // the vector format. Reconnect for queries but keep published rows.
                if changed || state.table_epoch != model.table_epoch() {
                    state.query = None;
                    state.ranking = None;
                }
                state.progress.cause = model.waits_on_battery().then_some("on_battery");
                state.progress.download_bytes = None;
                state.model_key = Some(model.key().to_owned());
                state.table_epoch = model.table_epoch();
                state.model = Some(Arc::new(Mutex::new(model)));
            }
            Err(error) => {
                state.model = None;
                state.model_key = None;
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
            if state.waiting_for_code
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
                if more {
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
        state.retry = self.checkout_retry_timer(Instant::now() + RECHECK, |work| {
            work.document_vectors.state.lock().retry.take();
            // Text extraction, model installation and battery state can all
            // change without a notification from the source file's watcher.
            work.start_document_vectors(true);
        });
    }

    fn document_vector_round(self: &Arc<Self>) -> bool {
        self.probe_document_model(false);
        let (settings, model, mut round, notes) = {
            let mut state = self.document_vectors.state.lock();
            let (Some(settings), Some(model)) = (state.settings.clone(), state.model.clone())
            else {
                return false;
            };
            let dirty = std::mem::take(&mut state.dirty);
            let round = state.round.take().filter(|_| !dirty);
            (settings, model, round, state.notes_ready)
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
            self.document_vector_failure(&settings, "document_vector_store_unavailable");
            return false;
        };
        let Ok(membership) = store.membership(root, model.key()) else {
            self.document_vector_failure(&settings, "document_vector_store_unavailable");
            return false;
        };
        if model.waits_on_battery() {
            let total = round.as_ref().map(|round| round.total).or_else(|| {
                self.survey_document_vectors(&membership, notes)
                    .map(|round| round.total)
            });
            let ready = membership.ready_files();
            let view = store.vectors(membership).ok().flatten();
            drop(model);
            let mut state = self.document_vectors.state.lock();
            if current(&state, &settings) {
                state.vectors = view.map(Arc::new);
                state.progress.bytes = state.vectors.as_ref().map_or(0, |view| view.bytes());
                if let Some(total) = total {
                    state.progress.total = total;
                    state.progress.ready = ready.min(total);
                }
                state.round = round;
            }
            drop(state);
            self.prepare_document_query(&settings);
            return false;
        }
        let Some(mut round) = round
            .take()
            .or_else(|| self.survey_document_vectors(&membership, notes))
        else {
            return false;
        };
        {
            let mut state = self.document_vectors.state.lock();
            if current(&state, &settings) {
                state.progress.total = round.total;
            }
        }
        let Ok(known) = store.vectors(membership.clone()) else {
            self.document_vector_failure(&settings, "document_vector_store_unavailable");
            return false;
        };
        let list = DocumentList::load(&settings.cache, root);
        let mut inputs = Vec::<(PassageKey, String)>::new();
        let mut scheduled = HashSet::new();
        let mut updates = std::mem::take(&mut round.removals);
        let mut awaiting = Vec::new();
        let mut collected_bytes = 0;
        for _ in 0..FILES_PER_ROUND {
            if self.documents_stopped() || !aft_base::read_deny::may_send() {
                return false;
            }
            let Some(path) = round.files.pop_front() else {
                break;
            };
            let Some(relative) = path
                .strip_prefix(root)
                .ok()
                .filter(|path| path.to_str().is_some())
            else {
                continue;
            };
            let deadline = Instant::now() + RECHECK;
            let Some(passages) = saved_inputs(&path, relative, &settings.cache, &list, deadline)
            else {
                // A failed read cannot establish that the saved membership is gone.
                continue;
            };
            let all = passages.iter().map(|(key, _)| *key).collect::<Vec<_>>();
            let available = (PASSAGES_PER_FOLDER - round.passages).min(all.len());
            round.passages += available;
            round.excess += all.len() - available;
            let admitted = &all[..available];
            let member = PreparedFile::new(&all, admitted.to_vec());
            let missing = known
                .as_ref()
                .map_or_else(|| admitted.to_vec(), |view| view.missing(admitted));
            if missing.is_empty() {
                round.ready += usize::from(available != 0);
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
                awaiting.push((relative.to_path_buf(), all, admitted, missing));
            }
            // A few very long books can otherwise turn a file-count round
            // into a large allocation on the lowest-priority worker.
            if collected_bytes >= 32 << 20 {
                break;
            }
        }
        let mut vectors = HashMap::new();
        let mut backend_failed = false;
        for batch in inputs.chunks_mut(model.batch_size()) {
            if self.documents_stopped() || !aft_base::read_deny::may_send() {
                return false;
            }
            let texts = batch
                .iter_mut()
                .map(|(_, text)| std::mem::take(text))
                .collect();
            match model.batch(settings.semantic.documents, texts) {
                Ok(rows) if rows.len() == batch.len() => {
                    backend_failed |= rows.iter().any(Option::is_none);
                    vectors.extend(
                        batch
                            .iter()
                            .zip(rows)
                            .filter_map(|((key, _), row)| row.map(|vector| (*key, vector))),
                    );
                }
                _ => {
                    backend_failed = true;
                    break;
                }
            }
        }
        for (path, all, admitted, missing) in awaiting {
            let admitted_count = admitted.len();
            let stored: Vec<_> = admitted
                .into_iter()
                .filter(|key| !missing.contains(key) || vectors.contains_key(key))
                .collect();
            round.ready += usize::from(stored.len() == admitted_count);
            if !stored.is_empty() {
                updates.push((path, Some(PreparedFile::new(&all, stored))));
            }
        }
        if !aft_base::read_deny::may_send() {
            return false;
        }
        let done = round.files.is_empty();
        let next = if !updates.is_empty() || (done && membership.visit_due()) {
            let Ok(saved) = store.publish(
                root,
                model.key(),
                updates,
                vectors,
                &round.priority,
                known.as_ref(),
            ) else {
                self.document_vector_failure(&settings, "document_vector_store_unavailable");
                return false;
            };
            store.vectors(saved).ok().flatten()
        } else {
            known
        };
        drop(model);
        let mut state = self.document_vectors.state.lock();
        if !current(&state, &settings) {
            return false;
        }
        let clean = done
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
            cause: backend_failed.then_some("document_embedding_failed"),
            download_bytes: None,
        };
        state.round = (!done && !backend_failed).then_some(round);
        drop(state);
        self.prepare_document_query(&settings);
        if clean {
            let _ = store.clean(settings.checkout_retention);
        }
        !done && !backend_failed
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

    fn document_vector_failure(&self, settings: &Arc<Settings>, cause: &'static str) {
        let mut state = self.document_vectors.state.lock();
        if current(&state, settings) {
            state.progress.cause = Some(cause);
        }
    }

    fn survey_document_vectors(
        &self,
        old: &crate::document_plane::Membership,
        notes: bool,
    ) -> Option<Round> {
        let root = self.checkout.root();
        let view = self.checkout.view()?;
        let listing = ViewScope::of(view, root)?;
        let mut plain = HashMap::new();
        let mut files: Vec<_> = listing
            .listing_rows()
            .filter(|(path, _)| {
                (Format::from_name(path).is_some() || (notes && document_plane::is_note(path)))
                    && !crate::data_layer::read_fence::refuses(path)
                    && !aft_base::project_content::is_in_closed_cortexkit_data(path)
                    && document_plane::plain_parent(path, &mut plain)
            })
            .collect();
        files.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        files.truncate(MAX_DOCUMENTS);
        let removals = old
            .files()
            .filter(|path| {
                let path = root.join(path);
                document_plane::gone_below(&path, root)
            })
            .map(|path| (path.to_path_buf(), None))
            .collect();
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
            files: files.into_iter().map(|(path, _)| path).collect(),
            ready: 0,
            passages: 0,
            excess: 0,
            removals,
        })
    }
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
    cache: &Path,
    list: &DocumentList,
    deadline: Instant,
) -> Option<Vec<(PassageKey, String)>> {
    let mut inputs = Vec::new();
    let mut collect = |passage: passages::Passage<'_>| {
        let text = document_plane::passage_input(path, &passage);
        inputs.push((PassageKey::of(&text), text));
        true
    };
    if document_plane::is_note(path) {
        passages::for_each_note(&source::read_note(path, deadline).ok()?, &mut collect);
    } else {
        let opened = source::OpenDocument::open_search(path, deadline).ok()?;
        let identity = list.known(relative, opened.stamp.as_ref()?)?;
        let source::Outcome::Text(text) = source::known(cache, identity)? else {
            return None;
        };
        passages::for_each(&text, &mut collect);
    }
    Some(inputs)
}
