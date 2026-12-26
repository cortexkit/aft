//! The vault's advertised worker-approval support, shared across commands.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use subc_client_rs::ConsumerOptions;
use tokio::sync::watch;

pub(super) const VAULT: &str = "claustrum";
pub(super) const CAPABILITY: &str = "secret-workers-choice/v1";
const KEEP: Duration = Duration::from_secs(30);
const KEEP_FAILED: Duration = Duration::from_secs(2);
const FIRST_LOOKUP_WAIT: Duration = Duration::from_millis(300);
const MAX_DAEMONS: usize = 8;

#[derive(Default)]
struct State {
    answer: Option<bool>,
    refresh_after: Option<Instant>,
    pending: Option<watch::Receiver<()>>,
}

// Forgetting a slot detaches any ongoing lookup, so an old answer cannot
// restore support after a refusal.
type Slot = Arc<Mutex<State>>;
static ANSWERS: LazyLock<Mutex<HashMap<PathBuf, Slot>>> = LazyLock::new(Mutex::default);

pub(super) fn prepare(path: &Path) {
    prepare_at(path, Instant::now());
}

pub(super) fn prepare_at(path: &Path, now: Instant) {
    let (slot, finished) = {
        let mut answers = ANSWERS.lock();
        answers.retain(|_, slot| {
            let state = slot.lock();
            state.answer.is_some()
                || state.pending.is_some()
                || state.refresh_after.is_some_and(|until| now < until)
        });
        if !answers.contains_key(path) && answers.len() >= MAX_DAEMONS {
            return;
        }
        let slot = answers.entry(path.to_owned()).or_default();
        let mut state = slot.lock();
        if state.pending.is_some() || state.refresh_after.is_some_and(|until| now < until) {
            return;
        }
        let (finished, pending) = watch::channel(());
        state.pending = Some(pending);
        (Arc::clone(slot), finished)
    };
    let path = path.to_owned();
    let background_slot = Arc::clone(&slot);
    if std::thread::Builder::new()
        .name("aft-vault-catalog".into())
        .spawn(move || {
            let answer = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .and_then(|runtime| runtime.block_on(lookup(&path)));
            finish(&background_slot, answer);
            drop(finished);
        })
        .is_err()
    {
        finish(&slot, None);
    }
}

fn finish(slot: &Slot, answer: Option<bool>) {
    let mut state = slot.lock();
    // The vault files separate approval cards for the Fonso alone and for
    // the Fonso with its workers. Keep the same choice when refreshing so a
    // slow or failed lookup doesn't open a second card for the same key.
    let keep = if let Some(supports) = answer {
        state.answer = Some(supports);
        KEEP
    } else {
        KEEP_FAILED
    };
    state.pending = None;
    state.refresh_after = Some(Instant::now() + keep);
}

async fn lookup(path: &Path) -> Option<bool> {
    tokio::time::timeout(crate::secret::port_targets::TIMEOUT, async {
        let consumer = aft_base::registration::connect_consumer(
            "secret_workers_choice",
            path,
            ConsumerOptions::default(),
        )
        .await
        .ok()?;
        let listed = aft_base::protocol::module_list::listed_module(&consumer, VAULT)
            .await
            .ok();
        let _ = consumer.close().await;
        let module = listed??;
        Some(
            module
                .capabilities
                .is_some_and(|caps| caps.provides.iter().any(|name| name == CAPABILITY)),
        )
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn cached(path: &Path) -> Option<bool> {
    ANSWERS.lock().get(path).and_then(|slot| slot.lock().answer)
}

pub(super) async fn supported(path: &Path, request_deadline: tokio::time::Instant) -> bool {
    let pending = {
        let answers = ANSWERS.lock();
        let Some(slot) = answers.get(path) else {
            return false;
        };
        let state = slot.lock();
        if let Some(supports) = state.answer {
            return supports;
        }
        state.pending.clone()
    };
    if let Some(mut pending) = pending {
        let until = (tokio::time::Instant::now() + FIRST_LOOKUP_WAIT).min(request_deadline);
        // The lookup drops its sender once the cache has been updated.
        let _ = tokio::time::timeout_at(until, pending.changed()).await;
    }
    cached(path).unwrap_or(false)
}

pub(super) fn forget(path: &Path) {
    ANSWERS.lock().remove(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_lookup(path: &Path) -> (Slot, watch::Sender<()>) {
        let (finished, pending) = watch::channel(());
        let slot = Arc::new(Mutex::new(State {
            pending: Some(pending),
            ..State::default()
        }));
        ANSWERS.lock().insert(path.to_owned(), Arc::clone(&slot));
        (slot, finished)
    }

    #[tokio::test(start_paused = true)]
    async fn first_lookup_can_supply_coverage_during_the_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, finished) = pending_lookup(dir.path());
        let started = tokio::time::Instant::now();
        let done = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            finish(&slot, Some(true));
            drop(finished);
        });
        assert!(supported(dir.path(), started + Duration::from_secs(2)).await);
        assert_eq!(started.elapsed(), Duration::from_millis(100));
        done.await.unwrap();
        forget(dir.path());
    }

    #[tokio::test(start_paused = true)]
    async fn first_lookup_wait_is_capped_at_300_ms_and_the_request_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let (_slot, _finished) = pending_lookup(dir.path());
        let started = tokio::time::Instant::now();
        assert!(!supported(dir.path(), started + Duration::from_secs(2)).await);
        assert_eq!(started.elapsed(), Duration::from_millis(300));
        let started = tokio::time::Instant::now();
        assert!(!supported(dir.path(), started + Duration::from_millis(80)).await);
        assert_eq!(started.elapsed(), Duration::from_millis(80));
        forget(dir.path());
    }

    #[test]
    fn failed_refresh_keeps_the_last_answer_until_a_successful_lookup_changes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (slot, _finished) = pending_lookup(dir.path());
        finish(&slot, Some(true));
        finish(&slot, None);
        assert_eq!(cached(dir.path()), Some(true));
        finish(&slot, Some(false));
        assert_eq!(cached(dir.path()), Some(false));
        forget(dir.path());
    }
}
