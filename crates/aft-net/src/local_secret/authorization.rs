//! Shared custody fences for a call's authorization and lifetime generations.

use super::AuthorizationStamp;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};
use subc_protocol::scope::ScopeStamp;

/// A scope-generation fence. Revocation waits for any synchronous custody
/// transfer already holding a read guard to finish.
pub struct Authorization(RwLock<AuthorizationState>);

struct AuthorizationState {
    scope: AuthorizationStamp,
    revoked: bool,
}

/// Intentionally not Send: a custody guard must not cross an await.
pub struct AuthorizationGuard<'a> {
    _guard: RwLockReadGuard<'a, AuthorizationState>,
}

impl Authorization {
    pub fn new(stamp: &ScopeStamp) -> Self {
        Self(RwLock::new(AuthorizationState {
            scope: AuthorizationStamp::from(stamp),
            revoked: false,
        }))
    }

    pub fn revoke(&self) {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .revoked = true;
    }

    pub fn hold(&self, stamp: &ScopeStamp) -> Option<AuthorizationGuard<'_>> {
        let guard = self.0.read().ok()?;
        if guard.revoked || guard.scope != AuthorizationStamp::from(stamp) {
            None
        } else {
            Some(AuthorizationGuard { _guard: guard })
        }
    }

    pub fn is_current(&self, stamp: &ScopeStamp) -> bool {
        self.hold(stamp).is_some()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_epoch(&self, epoch: u64) {
        self.0.write().unwrap().scope.scope_epoch = epoch;
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn write_blocked_for_test(&self) -> bool {
        matches!(self.0.try_write(), Err(std::sync::TryLockError::WouldBlock))
    }
}

const TOMBSTONE_VALIDITY: Duration = Duration::from_secs(600);
// This bounds identity-only bookkeeping, not an agent-visible result list.
const MAX_TOMBSTONES: usize = 4096;

struct Entry {
    authorization: AuthorizationStamp,
    lifetime: AuthorizationStamp,
    fence: Arc<Authorization>,
}

struct Tombstone {
    stamp: AuthorizationStamp,
    ended: Instant,
}

struct Registry {
    entries: Vec<Entry>,
    ended: VecDeque<Tombstone>,
    evictions: u64,
}
impl Registry {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            ended: VecDeque::new(),
            evictions: 0,
        }
    }
    fn prune(&mut self, now: Instant) {
        while self
            .ended
            .front()
            .is_some_and(|item| now.saturating_duration_since(item.ended) >= TOMBSTONE_VALIDITY)
        {
            self.ended.pop_front();
        }
    }
    fn get(
        &mut self,
        authorization: &ScopeStamp,
        lifetime: &ScopeStamp,
        now: Instant,
    ) -> Option<Arc<Authorization>> {
        self.prune(now);
        let a = AuthorizationStamp::from(authorization);
        let l = AuthorizationStamp::from(lifetime);
        if self
            .ended
            .iter()
            .any(|item| item.stamp == a || item.stamp == l)
        {
            return None;
        }
        if let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.authorization == a && entry.lifetime == l)
        {
            return Some(entry.fence.clone());
        }
        let fence = Arc::new(Authorization::new(authorization));
        self.entries.push(Entry {
            authorization: a,
            lifetime: l,
            fence: fence.clone(),
        });
        Some(fence)
    }

    fn revoke(&mut self, stamp: &ScopeStamp, now: Instant) {
        self.prune(now);
        let stamp = AuthorizationStamp::from(stamp);
        self.entries.retain(|entry| {
            if entry.authorization == stamp || entry.lifetime == stamp {
                entry.fence.revoke();
                false
            } else {
                true
            }
        });
        if !self.ended.iter().any(|item| item.stamp == stamp) {
            if self.ended.len() == MAX_TOMBSTONES {
                self.ended.pop_front();
                self.evictions = self.evictions.saturating_add(1);
            }
            self.ended.push_back(Tombstone { stamp, ended: now });
        }
    }

    fn clear(&mut self) {
        self.entries.retain(|entry| {
            #[cfg(any(test, feature = "test-support"))]
            if ISOLATED.lock().unwrap().contains(&entry.authorization) {
                return true;
            }
            entry.fence.revoke();
            false
        });
        self.ended.clear();
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry::new());

#[cfg(any(test, feature = "test-support"))]
static ISOLATED: Mutex<Vec<AuthorizationStamp>> = Mutex::new(Vec::new());

/// Keep a test's scope when another test in the same process ends its daemon
/// runtime. `revoke` still ends it.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn isolate_from_runtime_end(stamp: &ScopeStamp) {
    ISOLATED
        .lock()
        .unwrap()
        .push(AuthorizationStamp::from(stamp));
}

pub fn for_call(authorization: &ScopeStamp, lifetime: &ScopeStamp) -> Option<Arc<Authorization>> {
    REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(authorization, lifetime, Instant::now())
}

pub fn revoke(stamp: &ScopeStamp) {
    REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .revoke(stamp, Instant::now());
}

pub fn runtime_ended() {
    REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

#[derive(serde::Serialize)]
pub struct Health {
    pub active_fences: usize,
    pub ended_generations: usize,
    pub tombstone_evictions: u64,
}
pub fn health() -> Health {
    let mut registry = REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.prune(Instant::now());
    Health {
        active_fences: registry.entries.len(),
        ended_generations: registry.ended.len(),
        tombstone_evictions: registry.evictions,
    }
}

// Sudo grants are once-only. SSH/Git must also revoke saved authorizations when
// their associated rule lease is removed, rather than when a route closes.

#[cfg(test)]
mod tests {
    use super::*;
    fn stamp(reference: &str, epoch: u64) -> ScopeStamp {
        serde_json::from_value(serde_json::json!({"owner":{"kind":"reserved","module_id":"prefrontal-core"},"kind":"head","ref":reference,"scope_epoch":epoch,"owner_authorized":true})).unwrap()
    }
    #[test]
    fn generations_share_fences_and_rebind_only_revokes_the_old_generation() {
        let now = Instant::now();
        let mut registry = Registry::new();
        let old = stamp("head", 1);
        let new = stamp("head", 2);
        let a = registry.get(&old, &old, now).unwrap();
        assert!(Arc::ptr_eq(&a, &registry.get(&old, &old, now).unwrap()));
        let b = registry.get(&new, &new, now).unwrap();
        registry.revoke(&old, now);
        assert!(a.hold(&old).is_none());
        assert!(b.hold(&new).is_some());
        assert!(
            registry.get(&old, &old, now).is_none(),
            "a stale registration cannot recreate revoked custody"
        );
        assert_eq!(registry.entries.len(), 1);
        registry.revoke(&new, now);
        assert!(registry.entries.is_empty());
    }
    #[test]
    fn either_generation_ends_composite_custody_and_runtime_end_clears_all() {
        let mut registry = Registry::new();
        let now = Instant::now();
        let head = stamp("head", 1);
        let run = stamp("run", 1);
        let a = registry.get(&head, &run, now).unwrap();
        registry.revoke(&run, now);
        assert!(a.hold(&head).is_none());
        assert!(registry.entries.is_empty());
        assert!(registry.get(&head, &run, now).is_none());
        let b = registry.get(&head, &head, now).unwrap();
        registry.clear();
        assert!(b.hold(&head).is_none());
        assert!(registry.entries.is_empty() && registry.ended.is_empty());
    }
    #[test]
    fn a_route_close_does_not_touch_the_registry() {
        let mut registry = Registry::new();
        let now = Instant::now();
        let head = stamp("head", 1);
        let a = registry.get(&head, &head, now).unwrap();
        // A route closing does not change registry state. Only a confirmed scope
        // end revokes the matching authorization or lifetime generation.
        assert!(a.hold(&head).is_some());
        assert_eq!(registry.entries.len(), 1);
        assert!(registry.ended.is_empty());
    }
    #[test]
    fn ended_generation_bookkeeping_expires_and_has_a_hard_bound() {
        let mut registry = Registry::new();
        let now = Instant::now();
        for epoch in 0..MAX_TOMBSTONES as u64 + 2 {
            let scope = stamp("head", epoch);
            registry.get(&scope, &scope, now).unwrap();
            registry.revoke(&scope, now);
        }
        assert!(registry.entries.is_empty());
        assert_eq!(registry.ended.len(), MAX_TOMBSTONES);
        assert_eq!(registry.evictions, 2);
        registry.prune(now + TOMBSTONE_VALIDITY);
        assert!(registry.ended.is_empty());
    }
}
