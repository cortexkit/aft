use super::{signal_configure_deferred_walk_start_for_test, ConfigureWarningWork};
use super::{
    AppContext, Config, FileServerSelection, LangId, LspWarningCandidates, WarningBoundary,
};
use crate::config::UserServerDef;
use crate::parser::detect_language;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

// Some inputs, such as tooling markers outside the root or edits while the
// watcher is off, may not send an event. Do not retain those results indefinitely.
const MAX_DISCOVERY_AGE: Duration = Duration::from_secs(30);

#[derive(PartialEq, Eq)]
struct Key {
    root: PathBuf,
    generation: u64,
    watcher_gap: u64,
    file_observations: (u64, u64),
    // Watcher observations advance before their paths reach the checkout.
    // The applied view distinguishes discovery before and after that delivery.
    inventory_generation: Option<String>,
    servers: Vec<UserServerDef>,
    disabled: HashSet<String>,
    enable_ty: bool,
    #[cfg(feature = "wasm-grammars")]
    grammar_storage: PathBuf,
}

struct Entry {
    owner: Weak<AtomicU64>,
    key: Key,
    slot: Arc<DiscoverySlot>,
}

// One result or in-flight discovery per live root context. The generation
// flag identifies its owner without keeping a retired context alive.
static CACHE: LazyLock<Mutex<HashMap<usize, Entry>>> = LazyLock::new(Mutex::default);

pub(super) fn slot(work: &ConfigureWarningWork, ctx: &AppContext) -> Arc<DiscoverySlot> {
    let Config {
        lsp_servers,
        disabled_lsp,
        experimental_lsp_ty,
        ..
    } = work.config.as_ref();
    let key = Key {
        root: work.root.clone(),
        generation: work.generation,
        watcher_gap: ctx.watcher_gap_epoch(),
        file_observations: ctx.watcher_counters().file_observation_stamp(),
        inventory_generation: crate::inspect::data_sources::bound_inventory_generation(&work.root),
        servers: lsp_servers.clone(),
        disabled: disabled_lsp.clone(),
        enable_ty: *experimental_lsp_ty,
        #[cfg(feature = "wasm-grammars")]
        grammar_storage: aft_base::cache_location::cache_root(&work.config),
    };
    let owner = Arc::downgrade(&work.generation_flag);
    let id = owner.as_ptr() as usize;
    let mut cache = CACHE.lock();
    cache.retain(|_, entry| entry.owner.strong_count() != 0);
    if let Some(entry) = cache.get(&id).filter(|entry| entry.key == key) {
        return Arc::clone(&entry.slot);
    }
    let slot = Arc::new(DiscoverySlot::default());
    cache.insert(
        id,
        Entry {
            owner,
            key,
            slot: Arc::clone(&slot),
        },
    );
    slot
}

pub(super) struct Discovery {
    pub(super) languages: HashSet<LangId>,
    pub(super) lsp: LspWarningCandidates,
}

#[derive(Default)]
pub(super) struct DiscoverySlot(Mutex<Option<(Instant, Arc<Discovery>)>>);

impl DiscoverySlot {
    pub(super) fn get(
        &self,
        work: &ConfigureWarningWork,
        boundary: &mut impl FnMut(WarningBoundary),
    ) -> Option<Arc<Discovery>> {
        if crate::data_layer::read_fence::active() {
            // A request-local walk must not share results across read policies.
            return Some(Arc::new(Discovery::collect(work, boundary)));
        }
        // Only background workers take this lock. Binds with the same root,
        // settings and file observations share one walk without delaying the reply.
        let mut saved = self.0.lock();
        if !work.is_current() {
            return None;
        }
        if let Some((_, discovery)) = saved
            .as_ref()
            .filter(|(at, _)| at.elapsed() < MAX_DISCOVERY_AGE)
        {
            return Some(Arc::clone(discovery));
        }
        let discovery = Arc::new(Discovery::collect(work, boundary));
        if !work.is_current() {
            return None;
        }
        *saved = Some((Instant::now(), Arc::clone(&discovery)));
        Some(discovery)
    }
}

impl ConfigureWarningWork {
    /// Use the source inventory of the root's text index, which a root that is
    /// just being opened publishes shortly after this starts. Walk the root
    /// only without one, stopping if a newer configure supersedes it.
    pub(super) fn visit_source_paths(
        &self,
        mut visit: impl FnMut(&Path),
        #[cfg(test)] boundary: &mut impl FnMut(WarningBoundary),
    ) {
        let miss = match crate::inspect::data_sources::bound_inventory_within(
            &self.root,
            self.index_wait,
            || self.is_current(),
        ) {
            Ok(inventory) => {
                #[cfg(test)]
                boundary(WarningBoundary::BufferedSourcePaths(
                    inventory.sources.len(),
                ));
                for path in inventory.sources {
                    visit(&path);
                }
                return;
            }
            Err(miss) => miss,
        };
        let started = Instant::now();
        let flag = self.generation_flag.clone();
        let generation = self.generation;
        let mut files = 0;
        for path in crate::callgraph::walk_project_files_while(
            &self.root,
            if crate::data_layer::read_fence::active() {
                crate::project_walk::IgnoreFileAccess::Fenced
            } else {
                crate::project_walk::IgnoreFileAccess::Allowed
            },
            move || flag.load(Ordering::SeqCst) == generation,
        ) {
            files += 1;
            visit(&path);
        }
        #[cfg(test)]
        boundary(WarningBoundary::BufferedSourcePaths(0));
        crate::slog_info!(
            "configure warning files walked: reason={} files={} ms={} root={}",
            miss.as_str(),
            files,
            started.elapsed().as_millis(),
            crate::logging::normalize_index_root(&self.root)
        );
    }
}

impl Discovery {
    pub(super) fn collect(
        work: &ConfigureWarningWork,
        boundary: &mut impl FnMut(WarningBoundary),
    ) -> Self {
        boundary(WarningBoundary::Walking);
        signal_configure_deferred_walk_start_for_test();
        let mut languages = HashSet::new();
        let mut lsp = LspWarningCandidates::default();
        let project_root = work.config.project_root.as_deref();
        let mut selection = FileServerSelection::new(&work.config);
        work.visit_source_paths(
            |path| {
                if let Some(language) = detect_language(path) {
                    languages.insert(language);
                }
                lsp.observe(path, project_root, selection.for_file(path));
            },
            #[cfg(test)]
            boundary,
        );
        Self { languages, lsp }
    }
}

#[cfg(test)]
#[path = "warning_index_wait_tests.rs"]
mod index_wait_tests;
