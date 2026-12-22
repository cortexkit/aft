//! Who is watching the shells list, which decides whether the watchdog
//! samples output sizes for it.
//!
//! The samples only feed that list, so the watchdog takes them while at least
//! one app watches. The numbers left from an earlier watch say nothing about
//! output written since, so every new watch and every direct request starts a
//! new generation, and a sample counts as current only within the generation
//! it was taken in.
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

#[derive(Default)]
#[doc(hidden)]
pub struct ShellViewers {
    watching: AtomicUsize,
    generation: AtomicU64,
}

/// One app's open watch. Dropping it ends the watch.
#[doc(hidden)]
pub struct ShellViewer(Arc<ShellViewers>);

impl Drop for ShellViewer {
    fn drop(&mut self) {
        self.0.watching.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ShellViewers {
    pub fn watch(self: &Arc<Self>) -> ShellViewer {
        // The generation moves first: a reader that sees the new viewer must
        // not take a sample from before it for a current one.
        self.expire_samples();
        self.watching.fetch_add(1, Ordering::SeqCst);
        ShellViewer(Arc::clone(self))
    }

    /// Make the next read of every task sample its files, as a direct request
    /// needs.
    pub fn expire_samples(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn watched(&self) -> bool {
        self.watching.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}
