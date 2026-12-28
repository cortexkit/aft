//! Tracks unused approvals and serializes access to an identical vault request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Instant;

use super::Request;

// The vault expires grants ten minutes after the yes. Keep the mark slightly
// longer so a clock discrepancy cannot make AFT forget a still-live grant.
pub(super) const MARK_LIFETIME: Duration = Duration::from_secs(605);
const MAX_MARKS: usize = 1024;

type Key = blake3::Hash;

#[derive(Default)]
pub(super) struct SudoGrants {
    gates: Mutex<HashMap<Key, Weak<AsyncMutex<()>>>>,
    // The digest covers the entire request, including the authorization scope
    // it was made under. No command or password is stored here. A restart loses
    // these marks, so a leftover grant may be accepted until the vault expires it.
    marks: Mutex<HashMap<Key, Instant>>,
}

impl SudoGrants {
    pub(super) fn shared() -> Arc<Self> {
        static GRANTS: OnceLock<Arc<SudoGrants>> = OnceLock::new();
        GRANTS.get_or_init(Arc::default).clone()
    }

    pub(super) async fn acquire(self: &Arc<Self>, request: &Request) -> SudoLease {
        let key = blake3::hash(&serde_json::to_vec(&request.to_params()).expect("sudo request"));
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            gates.retain(|_, gate| gate.strong_count() > 0);
            if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
                gate
            } else {
                let gate = Arc::new(AsyncMutex::new(()));
                gates.insert(key, Arc::downgrade(&gate));
                gate
            }
        };
        SudoLease {
            grants: self.clone(),
            key,
            _gate: gate.lock_owned().await,
        }
    }
}

pub(super) struct SudoLease {
    grants: Arc<SudoGrants>,
    key: Key,
    _gate: OwnedMutexGuard<()>,
}

impl SudoLease {
    pub(super) fn mark(&self) {
        let now = Instant::now();
        let mut marks = self.grants.marks.lock().unwrap();
        marks.retain(|_, end| *end > now);
        if marks.len() == MAX_MARKS && !marks.contains_key(&self.key) {
            let oldest = *marks.iter().min_by_key(|(_, end)| *end).unwrap().0;
            marks.remove(&oldest);
            crate::slog_warn!("local sudo: oldest unused vault approval mark dropped");
        }
        marks.insert(self.key, now + MARK_LIFETIME);
    }

    pub(super) fn is_marked(&self) -> bool {
        let now = Instant::now();
        let mut marks = self.grants.marks.lock().unwrap();
        marks.retain(|_, end| *end > now);
        marks.contains_key(&self.key)
    }

    pub(super) fn clear(&self) {
        self.grants.marks.lock().unwrap().remove(&self.key);
    }
}
