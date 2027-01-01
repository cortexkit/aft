use super::{AppContext, Arc, Config};
use std::sync::atomic::{AtomicUsize, Ordering};

thread_local! {
    /// Config snapshots pinned by the requests running on this thread, keyed
    /// by the identity of the `AppContext` they belong to.
    static CONFIG_PINS: std::cell::RefCell<Vec<(usize, Arc<Config>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn pinned_config_for(key: usize) -> Option<Arc<Config>> {
    CONFIG_PINS.with(|pins| {
        pins.borrow()
            .iter()
            .find(|(pinned_key, _)| *pinned_key == key)
            .map(|(_, config)| Arc::clone(config))
    })
}

pub(super) fn replace_pinned_config(key: usize, config: &Arc<Config>) {
    CONFIG_PINS.with(|pins| {
        if let Some(slot) = pins
            .borrow_mut()
            .iter_mut()
            .find(|(pinned_key, _)| *pinned_key == key)
        {
            slot.1 = Arc::clone(config);
        }
    });
}

// `try_update` is only available from Rust 1.99; retain checked allocation on the 1.92 MSRV.
#[allow(deprecated)]
pub(super) fn next_config_pin_identity() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    // A pin can survive moving or dropping its context. Addresses are reusable,
    // whereas these identities never name a later context on the same thread.
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .expect("context identity exhausted")
}

/// Releases a request's config pin; see [`AppContext::pin_config`].
pub struct ConfigPinGuard {
    key: Option<usize>,
    previous: Option<Arc<Config>>,
    // The pin lives in a thread-local, so the guard must drop on this thread.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for ConfigPinGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            if let Some(previous) = &self.previous {
                replace_pinned_config(key, previous);
                return;
            }
            CONFIG_PINS.with(|pins| {
                pins.borrow_mut()
                    .retain(|(pinned_key, _)| *pinned_key != key)
            });
        }
    }
}

impl AppContext {
    /// Pin the published configuration for the rest of the calling request.
    ///
    /// Until the guard drops, `config()` on this thread returns the snapshot
    /// that was published when the request was admitted, so a live config
    /// reload switches over between requests and never in the middle of one.
    /// A nested pin for the same context keeps the outer snapshot.
    pub fn pin_config(&self) -> ConfigPinGuard {
        self.pin_config_to(self.config())
    }

    /// Pin `snapshot` for the rest of the calling scope on this thread.
    ///
    /// Work a request hands to another thread (deferred LSP navigation,
    /// inspect, offloaded validation) captures `ctx.config()` while the
    /// request is being admitted and installs it here on the worker, so the
    /// worker keeps the request's admitted snapshot even if a live config
    /// reload publishes before the worker starts.
    pub fn pin_config_to(&self, snapshot: Arc<Config>) -> ConfigPinGuard {
        let key = self.config_pin_key();
        let pushed = CONFIG_PINS.with(|pins| {
            let mut pins = pins.borrow_mut();
            if pins.iter().any(|(pinned_key, _)| *pinned_key == key) {
                return false;
            }
            pins.push((key, snapshot));
            true
        });
        ConfigPinGuard {
            key: pushed.then_some(key),
            previous: None,
            _not_send: std::marker::PhantomData,
        }
    }

    /// Use the requesting chat's configuration in a job whose executor has
    /// already pinned the project's shared configuration. Inner tool work
    /// keeps the chat view; the rest of the executor job keeps its own pin.
    pub fn pin_route_config(&self, snapshot: Arc<Config>) -> ConfigPinGuard {
        let key = self.config_pin_key();
        let previous = CONFIG_PINS.with(|pins| {
            let mut pins = pins.borrow_mut();
            if let Some((_, config)) = pins.iter_mut().find(|(pinned, _)| *pinned == key) {
                Some(std::mem::replace(config, snapshot))
            } else {
                pins.push((key, snapshot));
                None
            }
        });
        ConfigPinGuard {
            key: Some(key),
            previous,
            _not_send: std::marker::PhantomData,
        }
    }
}
