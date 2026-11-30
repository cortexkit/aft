//! Tracks gaps between task JSON and its aft.db mirror.

use super::scoped_tasks::Selector;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use subc_protocol::scope::ScopeStamp;

// Live tickets must be tracked until they finish. Retain at most this many
// failed tasks per store. If a gap cannot be retained, the store must answer
// incomplete for every scope until restart: we no longer know what to repair.
const FAILED_TASK_LIMIT: usize = 4096;

#[derive(Default)]
struct Store {
    tasks: HashMap<String, Entry>,
    failed: usize,
    overflowed: bool,
}

#[derive(Default)]
struct Entry {
    outstanding: usize,
    failed: bool,
    scope: Option<ScopeStamp>,
}

type State = Arc<Mutex<Store>>;

fn stores() -> &'static Mutex<HashMap<PathBuf, State>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, State>>> = OnceLock::new();
    STORES.get_or_init(Default::default)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn storage_key(storage: &Path) -> PathBuf {
    storage.canonicalize().unwrap_or_else(|_| storage.into())
}

fn state(storage: &Path) -> Option<State> {
    let key = storage_key(storage);
    lock(stores()).get(&key).cloned()
}

/// A queued or in-flight write, with its task's lifecycle scope recorded in
/// the store. Superseding a write is not proof that the row has been repaired.
pub(crate) struct Ticket {
    state: State,
    task_id: String,
    outcome: Outcome,
}

enum Outcome {
    Failed(&'static str),
    Superseded,
    Written,
}

impl Ticket {
    pub(crate) fn new(storage: &Path, task_id: &str, scope: Option<&ScopeStamp>) -> Self {
        let key = storage_key(storage);
        let state = lock(stores()).entry(key).or_default().clone();
        let mut store = lock(&state);
        let entry = store.tasks.entry(task_id.to_owned()).or_default();
        entry.outstanding += 1;
        entry.scope = scope.cloned();
        drop(store);
        Self {
            state,
            task_id: task_id.to_owned(),
            outcome: Outcome::Failed("mirror_write_abandoned"),
        }
    }

    pub(crate) fn written(mut self) {
        self.outcome = Outcome::Written;
    }

    pub(crate) fn superseded(mut self) {
        self.outcome = Outcome::Superseded;
    }

    pub(crate) fn failed(mut self, reason: &'static str) {
        self.on_drop(reason);
    }

    pub(crate) fn on_drop(&mut self, reason: &'static str) {
        self.outcome = Outcome::Failed(reason);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut store = lock(&self.state);
        let Store {
            tasks,
            failed,
            overflowed,
        } = &mut *store;
        let entry = tasks
            .get_mut(&self.task_id)
            .expect("outstanding mirror ticket");
        entry.outstanding -= 1;
        let warning = match self.outcome {
            Outcome::Written if entry.failed => {
                entry.failed = false;
                *failed -= 1;
                None
            }
            Outcome::Failed(reason) if !entry.failed && *failed < FAILED_TASK_LIMIT => {
                entry.failed = true;
                *failed += 1;
                Some((reason, false))
            }
            Outcome::Failed(reason) if !entry.failed && !*overflowed => {
                *overflowed = true;
                Some((reason, true))
            }
            _ => None,
        };
        if entry.outstanding == 0 && !entry.failed {
            tasks.remove(&self.task_id);
        }
        drop(store);
        if let Some((reason, overflowed)) = warning {
            crate::slog_warn!(
                "bash_task mirror gap: task_id={} reason={reason} failure_limit_exceeded={overflowed}",
                self.task_id,
            );
        }
    }
}

/// A current row was written by a path that does not consume the failing ticket.
pub(crate) fn mirrored(storage: &Path, task_id: &str) {
    let Some(state) = state(storage) else { return };
    let mut store = lock(&state);
    let Some(entry) = store.tasks.get_mut(task_id) else {
        return;
    };
    if entry.failed {
        entry.failed = false;
        if entry.outstanding == 0 {
            store.tasks.remove(task_id);
        }
        store.failed -= 1;
    }
}

#[doc(hidden)]
pub fn authoritative(storage: &Path, scope: &Selector) -> bool {
    state(storage).is_none_or(|state| {
        let store = lock(&state);
        !store.overflowed
            && !store.tasks.values().any(|entry| {
                entry
                    .scope
                    .as_ref()
                    .is_none_or(|stamp| scope.matches(stamp))
            })
    })
}

#[derive(Default)]
struct Counts {
    outstanding: usize,
    failed: usize,
    failed_unknown_scope: usize,
}

impl Counts {
    fn add(&mut self, store: &Store) {
        self.failed += store.failed;
        for entry in store.tasks.values() {
            self.outstanding += usize::from(entry.outstanding != 0);
            self.failed_unknown_scope += usize::from(entry.failed && entry.scope.is_none());
        }
    }
}

#[doc(hidden)]
pub fn snapshot() -> serde_json::Value {
    let mut counts = Counts::default();
    let mut overflowed_stores = 0;
    for state in lock(stores()).values() {
        let store = lock(state);
        counts.add(&store);
        overflowed_stores += usize::from(store.overflowed);
    }
    // Failed task counts are lower bounds if any store hit the retention limit.
    serde_json::json!({
        "outstanding": counts.outstanding,
        "failed": counts.failed,
        "failed_unknown_scope": counts.failed_unknown_scope,
        "overflowed_stores": overflowed_stores,
    })
}

#[cfg(test)]
pub(super) fn outstanding(storage: &Path) -> usize {
    state(storage).map_or(0, |state| {
        lock(&state)
            .tasks
            .values()
            .filter(|e| e.outstanding != 0)
            .count()
    })
}

#[cfg(test)]
pub(super) fn test_selector(scope_ref: &str) -> Selector {
    Selector {
        owner: subc_protocol::Principal::Direct {},
        scope_ref: scope_ref.into(),
        epoch: 1,
    }
}

#[cfg(test)]
pub(super) fn test_stamp(scope: &Selector) -> ScopeStamp {
    ScopeStamp::new(
        scope.owner.clone(),
        scope.scope_ref.clone(),
        scope.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    )
}

#[cfg(test)]
mod tests;
