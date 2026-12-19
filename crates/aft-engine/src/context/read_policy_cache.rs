use crate::{access_policy::AccessPolicy, db::access_grants::ScopeKey};
use std::{cell::RefCell, rc::Rc, sync::Arc};

// Synchronous request lifetime only. Context, scope and approval-route
// identity keep nested calls from borrowing another authority snapshot.
pub(super) struct Entry {
    context: usize,
    request: String,
    scope: Option<ScopeKey>,
    scope_grants_denial: Option<crate::access_policy::ScopeGrantsDenial>,
    route_generation: u64,
    policy: RefCell<Option<Arc<AccessPolicy>>>,
    unrestored: RefCell<Option<Vec<crate::context::launch_grants::UnrestoredGrant>>>,
    drain_waited: std::cell::Cell<bool>,
}

impl Entry {
    fn clear(&self) {
        self.policy.borrow_mut().take();
        self.unrestored.borrow_mut().take();
    }

    pub(super) fn get(&self) -> Option<Arc<AccessPolicy>> {
        self.policy.borrow().clone()
    }
    pub(super) fn set(&self, policy: Arc<AccessPolicy>) {
        *self.policy.borrow_mut() = Some(policy);
    }
    pub(super) fn first_drain_wait(&self) -> bool {
        !self.drain_waited.replace(true)
    }
    pub(super) fn unrestored(&self) -> Option<Vec<crate::context::launch_grants::UnrestoredGrant>> {
        self.unrestored.borrow().clone()
    }
    pub(super) fn set_unrestored(
        &self,
        grants: Vec<crate::context::launch_grants::UnrestoredGrant>,
    ) {
        *self.unrestored.borrow_mut() = Some(grants);
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Entry>>> = const { RefCell::new(None) };
}

pub(super) fn current(context: usize, request: &str) -> Option<Rc<Entry>> {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|entry| {
                let authority_matches = crate::access_policy::scope_matches(&entry.scope)
                    && entry.scope_grants_denial == crate::access_policy::scope_grants_denial()
                    && entry.route_generation == crate::access_policy::ask_route_generation();
                if !authority_matches {
                    entry.clear();
                }
                entry.context == context && entry.request == request && authority_matches
            })
            .cloned()
    })
}

pub(super) fn with<R>(context: usize, request: &str, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Rc<Entry>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let entry = Rc::new(Entry {
        context,
        request: request.to_owned(),
        scope: crate::access_policy::current_scope(),
        scope_grants_denial: crate::access_policy::scope_grants_denial(),
        route_generation: crate::access_policy::ask_route_generation(),
        policy: RefCell::new(None),
        unrestored: RefCell::new(None),
        drain_waited: std::cell::Cell::new(false),
    });
    let previous = CURRENT.with(|slot| slot.replace(Some(entry)));
    let _restore = Restore(previous);
    if let Some(previous) = &_restore.0 {
        // A nested call under another authority must not revive the outer
        // call's old grants when its cache slot is restored on return.
        if !crate::access_policy::scope_matches(&previous.scope)
            || previous.scope_grants_denial != crate::access_policy::scope_grants_denial()
            || previous.route_generation != crate::access_policy::ask_route_generation()
        {
            previous.clear();
        }
    }
    run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_policy_cache_restores_outer_entry_and_clears_on_unwind() {
        assert!(CURRENT.with(|slot| slot.borrow().is_none()));
        with(7, "same-request", || {
            let outer = current(7, "same-request").unwrap();
            with(7, "same-request", || {
                let inner = current(7, "same-request").unwrap();
                assert!(!Rc::ptr_eq(&outer, &inner));
            });
            assert!(Rc::ptr_eq(&outer, &current(7, "same-request").unwrap()));
        });
        assert!(CURRENT.with(|slot| slot.borrow().is_none()));
        let panicked = std::panic::catch_unwind(|| {
            with(7, "same-request", || panic!("cache lifetime probe"));
        });
        assert!(panicked.is_err());
        assert!(CURRENT.with(|slot| slot.borrow().is_none()));
        with(7, "same-request", || {
            assert!(current(7, "same-request").is_some())
        });
        assert!(CURRENT.with(|slot| slot.borrow().is_none()));
    }
}
