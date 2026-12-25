//! The root's ignore rules: what they are now, and how an evicted root gives
//! them up and gets them back.

use super::AppContext;
use crate::data_layer::ignore_rules::{IgnoreInputSnapshot, IgnoreMatcher};
use crate::watcher_filter::SharedGitignore;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

/// The compiled rules and whether they are here at all. "No matcher" and
/// "given up" are different answers: the first means the project ignores
/// nothing, the second that nobody may judge a path before the rules are
/// loaded again.
#[derive(Default)]
pub(super) struct IgnoreRules {
    slot: RwLock<Slot>,
    /// Held while missing rules are loaded, so two readers walk the project
    /// once.
    loading: parking_lot::Mutex<()>,
}

#[derive(Default)]
struct Slot {
    /// The handle the running watcher reads. Eviction replaces it instead of
    /// emptying it: a watcher that is still stopping keeps judging its last
    /// events by the rules it started with.
    shared: SharedGitignore,
    given_up: bool,
}

/// Rules an evicted root gave up. Freeing them takes many small steps, so the
/// caller drops them where nobody waits.
pub(super) struct ReleasedIgnoreRules {
    _matcher: SharedGitignore,
    _inputs: Option<IgnoreInputSnapshot>,
}

impl IgnoreRules {
    /// The loaded matcher, or `None` when the rules were given up.
    fn loaded(&self) -> Option<Option<Arc<IgnoreMatcher>>> {
        let slot = self.slot.read().unwrap_or_else(PoisonError::into_inner);
        (!slot.given_up).then(|| {
            slot.shared
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
    }

    fn given_up(&self) -> bool {
        self.slot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .given_up
    }
}

impl AppContext {
    /// Borrow the cached project gitignore matcher. Returns `None` when no
    /// project_root is configured or when the project has no gitignore files.
    ///
    /// Loads the rules first when eviction gave them up, which walks the
    /// project: never call it on the daemon's frame loop.
    pub fn gitignore(&self) -> Option<Arc<IgnoreMatcher>> {
        loop {
            if let Some(matcher) = self.gitignore.loaded() {
                return matcher;
            }
            self.load_missing_ignore_rules();
        }
    }

    /// The matcher as it stands, without loading rules that were given up.
    pub(super) fn loaded_ignore_rules(&self) -> Option<Arc<IgnoreMatcher>> {
        self.gitignore.loaded().flatten()
    }

    /// Shared gitignore matcher handle for the watcher filter thread.
    pub fn shared_gitignore(&self) -> SharedGitignore {
        let slot = self
            .gitignore
            .slot
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&slot.shared)
    }

    pub(super) fn set_gitignore(&self, matcher: Option<Arc<IgnoreMatcher>>) {
        {
            let mut slot = self
                .gitignore
                .slot
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *slot.shared.write().unwrap_or_else(PoisonError::into_inner) = matcher;
            slot.given_up = false;
        }
        let generation = self.gitignore_generation.load(Ordering::SeqCst) + 1;
        self.retire_ignored_pending_paths(generation);
        self.bump_gitignore_generation();
    }

    /// Clear any cached gitignore matcher without rebuilding.
    ///
    /// Used by `handle_configure` in degraded mode (e.g. `project_root == $HOME`)
    /// where running the gitignore-discovery walk would exceed the configure
    /// budget. Without a matcher the watcher event filter skips only its fixed
    /// list of folders, such as `.git` and `node_modules`.
    pub fn clear_gitignore(&self) {
        *self.gitignore_inputs.lock() = None;
        self.set_gitignore(None);
    }

    /// Gives up the rules of a root whose watcher has stopped, with the list
    /// of folders that watcher left out. The next watcher start or the next
    /// reader loads them again from the files. Returns `None`, giving up
    /// nothing, while a watcher runs (it would never see the reloaded rules)
    /// or when there is no matcher to free.
    ///
    /// The caller holds the lifecycle lock, so no watcher can start meanwhile.
    /// This must not take the watcher runtime lock: other threads take the
    /// lifecycle lock while holding that one.
    pub(super) fn release_ignore_rules(&self) -> Option<ReleasedIgnoreRules> {
        if self
            .watcher_thread
            .try_lock()?
            .as_ref()
            .is_some_and(|runtime| !runtime.is_finished())
        {
            return None;
        }
        let matcher = {
            let mut slot = self
                .gitignore
                .slot
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            slot.shared
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()?;
            slot.given_up = true;
            std::mem::take(&mut slot.shared)
        };
        self.watcher_counters().release_exclusion_paths();
        Some(ReleasedIgnoreRules {
            _matcher: matcher,
            _inputs: self.gitignore_inputs.lock().take(),
        })
    }

    /// Load the rules if none are published: never loaded, or given up by
    /// eviction. A degraded root (the home directory among them) gets "no
    /// matcher", because walking it for ignore files costs too much. Rules
    /// that were given up are always read again, also for a root nobody has
    /// open: that root had a matcher, so "nothing is ignored" would be wrong.
    pub fn load_missing_ignore_rules(&self) {
        if self.gitignore_published() {
            return;
        }
        let _loading = self.gitignore.loading.lock();
        if self.gitignore_published() {
            return;
        }
        if self.gitignore.given_up() || self.heavy_root_work_allowed() {
            self.rebuild_gitignore();
        } else {
            self.clear_gitignore();
        }
    }

    /// Load the rules again if eviction gave them up. A new watcher calls this
    /// before it starts, so its first event is judged by the project's rules.
    pub fn reload_given_up_ignore_rules(&self) {
        if self.gitignore.given_up() {
            self.load_missing_ignore_rules();
        }
    }

    /// Monotonic generation bumped after every matcher rebuild/clear. The
    /// watcher filter thread uses it to wait until the main thread has rebuilt
    /// ignore rules after it reports an ignore-file change.
    pub fn gitignore_generation(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.gitignore_generation)
    }

    /// Whether any matcher (including a deliberate "no matcher") has been
    /// published for this context, and eviction has not given it up since.
    ///
    /// Rebuilding, clearing, or confirming that the ignore files still match
    /// an earlier build all bump the generation. A `None` matcher at generation
    /// zero is "not known yet", not "this project ignores nothing".
    pub fn gitignore_published(&self) -> bool {
        self.gitignore_generation.load(Ordering::SeqCst) > 0 && !self.gitignore.given_up()
    }

    pub(super) fn bump_gitignore_generation(&self) {
        self.gitignore_generation.fetch_add(1, Ordering::SeqCst);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.watcher_counters()
            .wake_for_matcher(&self.gitignore_generation);
    }
}

#[cfg(test)]
mod release_tests;
