//! When a root's symbol cache is filled from the data layer's records.
//!
//! Every root is filled once for each generation of its cache, at most two
//! roots at a time, and the ones a tool call has reached go first. A root
//! that only workers use is left alone until its first tool call: after a
//! restart many such folders are bound that nobody calls again.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::data_layer::host::IndexHost;
use crate::data_layer::runtime::{DataCheckout, Pool, Turn};
use crate::executor::root_lifecycle::SubcLifecycleAdmission;
use crate::parser::{SharedSymbolCache, SymbolCache};
use crate::shared_timer::Timer;

/// How often a fill waiting for the checkout's first call graph looks again.
const WAIT_STEP: Duration = Duration::from_millis(250);

/// A root's fill while it waits, and whether a tool call has reached the
/// root since it was bound.
#[derive(Default)]
#[doc(hidden)]
pub struct SymbolPrewarm {
    called: Arc<AtomicBool>,
    /// Waits for the first tool call, or for a session other than a worker's.
    held: Mutex<Option<Fill>>,
    /// Looks for the checkout's first call graph.
    first_graph: Mutex<Option<Timer>>,
}

impl std::fmt::Debug for SymbolPrewarm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SymbolPrewarm")
            .field("called", &self.called)
            .finish_non_exhaustive()
    }
}

impl SymbolPrewarm {
    /// Notes a tool call on the root, and starts the fill that waited for
    /// one. Waits for no I/O.
    #[doc(hidden)]
    pub fn note_call(&self) {
        if !self.called.swap(true, Ordering::SeqCst) {
            self.release();
            // A fill already in line moves up.
            Pool::Symbols.start_ready();
        }
    }

    /// Forgets the calls so far: the root's last route closed.
    #[doc(hidden)]
    pub fn forget_calls(&self) {
        self.called.store(false, Ordering::SeqCst);
    }

    /// Starts the fill that waits, if one does.
    #[doc(hidden)]
    pub fn release(&self) {
        let held = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(fill) = held {
            fill.queue();
        }
    }

    fn hold(&self, fill: Fill) {
        let earlier = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(fill);
        drop(earlier);
        // A call that came just before found nothing to start.
        if self.called.load(Ordering::SeqCst) {
            self.release();
        }
    }
}

/// Fills the root's symbol cache from the data layer's records, when the data
/// layer builds a call graph for it: once for each root and cache generation,
/// so later calls for the same configuration change nothing. It waits for
/// the checkout's first call graph when none is published yet, since records
/// are stored with it, and stops when the cache is reset, the checkout is
/// replaced or the root is abandoned.
#[doc(hidden)]
pub fn root_bound(ctx: &dyn IndexHost, lifecycle: SubcLifecycleAdmission) {
    let Some(checkout) = ctx
        .data_checkout()
        .filter(|checkout| checkout.checkout().planes().callgraph)
    else {
        return;
    };
    let cache = ctx.symbol_cache();
    let Ok(generation) = cache.read().map(|cache| cache.generation()) else {
        return;
    };
    let root = checkout.root().to_path_buf();
    let Some(claim) = Claim::take(&cache, generation, &root) else {
        return;
    };
    let prewarm = ctx.symbol_prewarm();
    let fill = Fill {
        prewarm: Arc::downgrade(prewarm),
        called: Arc::clone(&prewarm.called),
        checkout: Arc::downgrade(&checkout),
        cache,
        generation,
        lifecycle,
        session: crate::log_ctx::current_context(),
        claim,
    };
    if checkout.only_workers() {
        prewarm.hold(fill);
        // Another session may have joined just before.
        if !checkout.only_workers() {
            prewarm.release();
        }
    } else {
        fill.queue();
    }
}

/// One root's fill for one generation of its cache.
struct Fill {
    prewarm: Weak<SymbolPrewarm>,
    called: Arc<AtomicBool>,
    checkout: Weak<DataCheckout>,
    cache: SharedSymbolCache,
    generation: u64,
    lifecycle: SubcLifecycleAdmission,
    session: Option<crate::log_ctx::SessionContext>,
    claim: Claim,
}

impl Fill {
    fn queue(self) {
        let called = Arc::clone(&self.called);
        Pool::Symbols.submit(Turn::Symbols { called }, Box::new(move || self.run()));
    }

    fn stop(&self) -> bool {
        let mut abandoned = false;
        self.lifecycle.cancel_if_abandoned(|| abandoned = true);
        abandoned
            || self.checkout.strong_count() == 0
            || !self
                .cache
                .read()
                .is_ok_and(|cache| cache.generation() == self.generation)
    }

    /// Whether the checkout holds published content records.
    fn published(&self) -> bool {
        self.checkout
            .upgrade()
            .is_some_and(|checkout| checkout.checkout().status().records_published)
    }

    fn run(self) {
        // A root closed while this waited is filled after its next bind.
        if self.stop() || self.lifecycle.is_unbound() {
            return;
        }
        if !self.published() {
            return self.wait_for_first_graph();
        }
        let Some(view) = self.checkout.upgrade().and_then(|checkout| checkout.view()) else {
            return;
        };
        crate::log_ctx::with_context(self.session.clone(), || {
            let started = Instant::now();
            match super::prewarm(&view, &self.cache, self.generation, &|| self.stop()) {
                Ok(report) => {
                    crate::slog_info!(
                        "pre-warmed symbol cache from the data layer: {} loaded, {} cached, {} left, {:.0} ms root={}",
                        report.loaded,
                        report.cached,
                        report.left,
                        started.elapsed().as_secs_f64() * 1000.0,
                        view.root().display()
                    );
                    if !report.stopped {
                        self.claim.keep();
                    }
                }
                Err(error) => crate::slog_warn!(
                    "data layer symbol prewarm failed for {}: {error}",
                    view.root().display()
                ),
            }
        });
    }

    /// Gives its place in the pool to another root until the checkout's
    /// first call graph is published, which can take minutes.
    fn wait_for_first_graph(self) {
        let Some(prewarm) = self.prewarm.upgrade() else {
            return;
        };
        let mut waiting = Some(self);
        let timer = Timer::at(Instant::now() + WAIT_STEP, move || {
            let fill = waiting.as_ref()?;
            if !fill.stop() && !fill.published() {
                return Some(Instant::now() + WAIT_STEP);
            }
            waiting.take()?.queue();
            None
        });
        match timer {
            Ok(timer) => {
                let earlier = prewarm
                    .first_graph
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .replace(timer);
                drop(earlier);
            }
            Err(error) => {
                tracing::warn!(code = ?error.kind(), error = %error, "data layer symbol prewarm could not start");
            }
        }
    }
}

/// A root and cache generation that a fill has run for or is owed to.
struct Claimed {
    cache: Weak<RwLock<SymbolCache>>,
    generation: u64,
    root: PathBuf,
    filled: bool,
}

impl Claimed {
    fn is(&self, cache: &Weak<RwLock<SymbolCache>>, generation: u64, root: &Path) -> bool {
        self.cache.ptr_eq(cache) && self.generation == generation && self.root == root
    }
}

fn claims() -> std::sync::MutexGuard<'static, Vec<Claimed>> {
    static CLAIMS: Mutex<Vec<Claimed>> = Mutex::new(Vec::new());
    CLAIMS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a fill of `cache` is still to come or running, so that it may hold
/// only the tables of files that were asked for one by one.
#[doc(hidden)]
pub fn fill_owed(cache: &SharedSymbolCache) -> bool {
    let cache = Arc::downgrade(cache);
    claims()
        .iter()
        .any(|claimed| !claimed.filled && claimed.cache.ptr_eq(&cache))
}

/// A fill's claim on its root and cache generation. Dropped without
/// [`Claim::keep`], it is given back, so a later bind tries again.
struct Claim {
    cache: Weak<RwLock<SymbolCache>>,
    generation: u64,
    root: PathBuf,
}

impl Claim {
    /// Claims `root` at `generation` of `cache`, unless a fill has.
    fn take(cache: &SharedSymbolCache, generation: u64, root: &Path) -> Option<Self> {
        let mut claims = claims();
        claims.retain(|claimed| claimed.cache.strong_count() > 0);
        let cache = Arc::downgrade(cache);
        if claims
            .iter()
            .any(|claimed| claimed.is(&cache, generation, root))
        {
            return None;
        }
        claims.push(Claimed {
            cache: cache.clone(),
            generation,
            root: root.to_path_buf(),
            filled: false,
        });
        Some(Self {
            cache,
            generation,
            root: root.to_path_buf(),
        })
    }

    fn holds(&self, claimed: &Claimed) -> bool {
        claimed.is(&self.cache, self.generation, &self.root)
    }

    /// Notes that the cache was filled.
    fn keep(&self) {
        for claimed in claims().iter_mut().filter(|claimed| self.holds(claimed)) {
            claimed.filled = true;
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        claims().retain(|claimed| claimed.filled || !self.holds(claimed));
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn already_claimed_for_test(cache: &SharedSymbolCache, generation: u64, root: &Path) -> bool {
    Claim::take(cache, generation, root).is_none()
}
