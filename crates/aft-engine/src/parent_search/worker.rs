//! The parent session worker: finds the children, opens the model that
//! embeds queries for them, and follows each child's project-wide inspect
//! results. Each child's text, call graph and meaning plane are its own
//! checkout in the index store (see `data_layer::parent`).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use aft_base::provider_vault::ReadError;
use aft_base::semantic_status::MeaningOff;

use super::{
    read, write, Child, ParentSemantic, ParentSession, Plane, DEFAULT_MAX_CHILD_REPOS,
    MAX_DISCOVERY_ENTRIES,
};

/// Longest the worker sleeps between two checks of its stop flag and
/// holders when no watcher event wakes it.
const TICK: Duration = Duration::from_millis(250);
/// How often a session looks for a model on a computer that has none it can
/// use, so a downloaded model is found within five minutes.
const MODEL_RECHECK: Duration = Duration::from_secs(300);
const MAX_SEMANTIC_RETRY: Duration = Duration::from_secs(5);

/// The shortest pause between two walks for repositories, however often files
/// outside every known repository change.
const MIN_WALK_PAUSE: Duration = Duration::from_secs(1);
/// The pause between two walks when nothing asks for one and a watcher runs.
/// Its events, its reported losses and its attachment each ask for a walk, so
/// this one only catches a change the watcher never told of.
const WATCHED_WALK_PAUSE: Duration = Duration::from_secs(5 * 60);
/// The pause is also this many times as long as the last walk took, so walking
/// a large folder again and again costs at most 2% of one core.
const WALK_PAUSE_FACTOR: u32 = 50;

/// When the last walk for repositories ended and how long it took.
struct LastWalk {
    ended: Instant,
    took: Duration,
}

impl LastWalk {
    /// Whether at least `pause` has passed, and more after a slow walk.
    fn paused(&self, pause: Duration) -> bool {
        self.ended.elapsed() >= pause.max(self.took.saturating_mul(WALK_PAUSE_FACTOR))
    }
}

pub(super) struct SemanticLoad {
    pub(super) plane: Plane<ParentSemantic>,
    retry: Option<(Instant, Duration)>,
}

impl SemanticLoad {
    pub(super) fn new(plane: Plane<ParentSemantic>) -> Self {
        Self { plane, retry: None }
    }

    fn due(&self) -> bool {
        (matches!(self.plane, Plane::Loading) || self.meaning_off())
            && self.retry.is_none_or(|(at, _)| Instant::now() >= at)
    }

    /// Whether the last attempt found that this computer has no usable model.
    fn meaning_off(&self) -> bool {
        matches!(&self.plane, Plane::Gap(reason) if MeaningOff::from_text(reason).is_some())
    }

    fn finish_attempt(&mut self, plane: Plane<ParentSemantic>) {
        self.plane = plane;
        if self.meaning_off() {
            self.retry = Some((Instant::now() + MODEL_RECHECK, MODEL_RECHECK));
            return;
        }
        self.retry = matches!(self.plane, Plane::Loading).then(|| {
            let delay = self
                .retry
                .map_or(TICK, |(_, delay)| (delay * 2).min(MAX_SEMANTIC_RETRY));
            (Instant::now() + delay, delay)
        });
    }
}

pub(super) fn run(weak: Weak<ParentSession>) {
    let Some(first) = weak.upgrade() else {
        return;
    };
    let Some((mut last_walk, _)) = discover(&first) else {
        return;
    };
    initial_load(&first);
    first.rounds.fetch_add(1, Ordering::SeqCst);
    crate::slog_info!(
        "parent folder loaded root={} children={}",
        first.root().display(),
        first.children().len()
    );
    let mut next_pointer_check = Instant::now() + first.pointer_interval;
    drop(first);
    loop {
        let Some(session) = weak.upgrade() else {
            return;
        };
        if session.stopped() {
            return;
        }
        if !session.held() {
            crate::slog_info!(
                "parent folder released root={} (no bound context holds it)",
                session.root().display()
            );
            session.stop();
            super::unregister(&session);
            return;
        }
        let paused = session.paused.load(Ordering::SeqCst);
        if !paused {
            start_semantic(&session);
            let check = Instant::now() >= next_pointer_check;
            // A change outside every known repository starts a walk soon.
            // Without a watcher no event tells of one, so every check walks.
            let unasked = if session.watcher.watched() {
                WATCHED_WALK_PAUSE
            } else {
                session.pointer_interval
            };
            let walk = session.walk_now.swap(false, Ordering::SeqCst)
                || check && last_walk.paused(unasked)
                || session.wants_walk() && last_walk.paused(MIN_WALK_PAUSE);
            if walk {
                let Some((walked, added)) = discover(&session) else {
                    return;
                };
                last_walk = walked;
                for child in added {
                    refresh_inspect(&session, &child);
                }
            }
            if check {
                refresh_publications(&session);
                session.rounds.fetch_add(1, Ordering::SeqCst);
                next_pointer_check = Instant::now() + session.pointer_interval;
            }
        }
        let wait = if paused {
            Duration::from_millis(20)
        } else {
            TICK.min(next_pointer_check.saturating_duration_since(Instant::now()))
        };
        // Hold no strong reference while waiting, so a dropped session ends.
        drop(session);
        if let Some(session) = weak.upgrade() {
            session.wait_for_wake(wait);
        }
    }
}

/// One full walk for the folder's repositories, and the children it added.
/// `None` when the session ended meanwhile. A child already served stays the
/// same `Child`, with the search engine and results it holds.
fn discover(session: &Arc<ParentSession>) -> Option<(LastWalk, Vec<Arc<Child>>)> {
    session.walks.fetch_add(1, Ordering::SeqCst);
    super::wait_for_discovery_hold(session.root());
    let mark = read(&session.known).unchecked.mark();
    let started = Instant::now();
    let served = session.children();
    let known = served
        .iter()
        .map(|child| child.root.clone())
        .collect::<Vec<_>>();
    let found = super::find_repositories(
        session.root(),
        DEFAULT_MAX_CHILD_REPOS,
        MAX_DISCOVERY_ENTRIES,
        &known,
    );
    if session.stopped() {
        return None;
    }
    let took = started.elapsed();
    let mut added = Vec::new();
    // A walk that could not read the folder changes nothing: what was not
    // looked at stays a gap, and the next walk tries again.
    if let Some(discovery) = found {
        let children = discovery
            .children
            .iter()
            .map(|root| {
                let same = served.iter().find(|child| child.root == *root);
                same.cloned().unwrap_or_else(|| {
                    let child = Arc::new(Child::new(session.root(), root.clone()));
                    added.push(Arc::clone(&child));
                    child
                })
            })
            .collect::<Vec<_>>();
        let first = session.discovery().is_none();
        let changed = !added.is_empty() || children.len() != served.len();
        let count = children.len();
        session.install(children, discovery, mark);
        if first || changed {
            crate::slog_info!(
                "parent folder discovered root={} children={count} elapsed_ms={}",
                session.root().display(),
                took.as_millis()
            );
        }
    }
    let ended = Instant::now();
    Some((LastWalk { ended, took }, added))
}

/// The first round after discovery: the query model, then each child's
/// inspect results.
fn initial_load(session: &ParentSession) {
    start_semantic(session);
    for child in session.children() {
        if session.stopped() {
            return;
        }
        refresh_inspect(session, &child);
    }
}

/// Follows each child's inspect results, which its own sessions store.
fn refresh_publications(session: &ParentSession) {
    for child in session.children() {
        if session.stopped() {
            return;
        }
        refresh_inspect(session, &child);
    }
}

fn refresh_inspect(session: &ParentSession, child: &Child) {
    if read(&child.inspect).is_some() {
        return;
    }
    // Opening read-only creates nothing in the child's inspect directory but
    // a read marker; `None` means the child's sessions never stored
    // project-wide inspect results. An open error is a failure, not absence.
    match crate::inspect::cache::InspectCache::open_readonly(
        session.storage.join("inspect"),
        child.root.clone(),
    ) {
        Ok(Some(cache)) => {
            *write(&child.inspect) = Some(Arc::new(cache));
        }
        Ok(None) => {}
        Err(error) => {
            session.note_child_failure(
                child,
                "parent_inspect",
                &format!("inspect cache unreadable: {error}"),
            );
        }
    }
}

fn start_semantic(session: &ParentSession) {
    let embedding = session.embedding();
    if read(&embedding.semantic).due() {
        let semantic = open_semantic(session.root(), &embedding.config, None);
        write(&embedding.semantic).finish_attempt(semantic);
    }
}

pub(super) fn open_semantic(
    root: &std::path::Path,
    config: &crate::config::SemanticBackendConfig,
    fingerprint: Option<&crate::semantic_index::SemanticIndexFingerprint>,
) -> Plane<ParentSemantic> {
    // A cold open must probe the embedding dimension. If the vault read is
    // still pending or failed temporarily, defer the probe. A warm open can
    // reuse its fingerprint and doesn't need to wait for the new key.
    let vault_key = config
        .api_key
        .as_ref()
        .filter(|_| {
            fingerprint.is_none()
                && config.backend == crate::config::SemanticBackend::OpenAiCompatible
        })
        .and_then(|key| key.vault()?.held().ok()?.upgrade());
    let vault_pending =
        || vault_key.as_ref().and_then(|key| key.cached_failure()) == Some(ReadError::Unavailable);
    if vault_pending() {
        return Plane::Loading;
    }
    let started = (|| -> Result<ParentSemantic, String> {
        let mut model = crate::semantic_index::EmbeddingModel::from_config(config)?;
        let fingerprint = match fingerprint {
            Some(fingerprint) => fingerprint.clone(),
            None => model.fingerprint(config)?,
        };
        Ok(ParentSemantic {
            model: std::sync::Mutex::new(Some(model)),
            fingerprint,
        })
    })();
    match started {
        Ok(semantic) => Plane::Ready(Arc::new(semantic)),
        Err(error)
            if crate::semantic_index::embedding_failure_is_transient(&error) && vault_pending() =>
        {
            Plane::Loading
        }
        Err(error) => {
            crate::slog_warn!(
                "parent folder embedding model unavailable root={} error={}",
                root.display(),
                error
            );
            Plane::Gap(format!("embedding model unavailable: {error}"))
        }
    }
}

#[cfg(test)]
#[test]
fn a_session_looks_for_a_model_again_every_five_minutes_while_there_is_none() {
    let mut load = SemanticLoad::new(Plane::Loading);
    assert!(load.due());
    load.finish_attempt(Plane::Gap(format!(
        "embedding model unavailable: {}",
        MeaningOff::NoModel.reason()
    )));
    assert!(!load.due(), "not before its time");
    let (at, delay) = load.retry.unwrap();
    assert_eq!(delay, Duration::from_secs(300));
    assert!(at > Instant::now() + Duration::from_secs(290));
    load.retry = Some((Instant::now(), delay));
    assert!(load.due());

    load.finish_attempt(Plane::Gap("embedding model unavailable: refused".into()));
    assert!(!load.due(), "a fault stays a gap, as before");
}
