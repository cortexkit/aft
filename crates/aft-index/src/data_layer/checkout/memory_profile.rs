use super::*;
use crate::data_layer::callgraph::resolver_pool;

impl GraphEngine {
    /// What the engine alone holds: neither the publication it started from
    /// nor what the process counts once for all engines
    /// ([`super::super::shared_files`]).
    pub(super) fn census_bytes(&self) -> u64 {
        use aft_store::heap::HeapBytes as _;
        let seen = &mut aft_store::heap::Seen::new().leaving_out_process_shared();
        MemoryParts::default().published(&self.published, seen);
        let (state, rest) = self.live.memory(seen);
        let mut parts = MemoryParts::default();
        parts.refreshed(&self.refreshed, seen);
        let bytes = state
            + rest
            + self.applied.heap_bytes(seen)
            + self.overlay.heap_bytes(seen)
            + parts.shared
            + parts.callgraph;
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }
}

impl Published {
    pub(super) fn track_owner(
        root: &PathBuf,
        identity: &String,
        segments: &Vec<Arc<Segment>>,
        texts: &Vec<(usize, TextSections)>,
    ) -> super::super::owner_memory::LiveOwner {
        let bytes = size_of::<Self>()
            + root.capacity()
            + identity.capacity()
            + segments.capacity() * size_of::<Arc<Segment>>()
            + texts.capacity() * size_of::<(usize, TextSections)>();
        super::super::owner_memory::GENERATIONS.track(bytes as u64)
    }
}

impl DataLayer {
    /// A data layer whose segment reads share a cache of `cache_bytes`, and
    /// whose builds use at most `threads` resolver threads.
    #[must_use]
    pub fn new(cache_bytes: usize, threads: usize) -> Self {
        Self {
            cache: Arc::new(BlockCache::new(cache_bytes)),
            threads: threads.max(1),
            memory_profile: false,
            policy: crate::data_layer::content::scan_policy(),
            engines: Arc::new(engines::EngineKeeper::new()),
            bound: Mutex::new(Vec::new()),
            facts: state_facts::FactStore::default(),
        }
    }

    pub(crate) fn with_memory_profile(threads: usize) -> Self {
        let profile = crate::memory::profile::current();
        let mut layer = Self::new(profile.block_cache_bytes, threads);
        layer.memory_profile = true;
        layer
    }

    pub(crate) fn apply_memory_profile(&self, profile: crate::memory::profile::MemoryProfile) {
        self.cache.set_budget(profile.block_cache_bytes);
    }

    pub(super) fn resolver_threads(&self) -> usize {
        if self.memory_profile {
            crate::memory::profile::current()
                .resolver_threads
                .unwrap_or(self.threads)
        } else {
            self.threads
        }
    }
}

impl Checkout {
    pub(super) fn cold_resolver_pool(&self) -> Result<resolver_pool::BuildPool, DataError> {
        resolver_pool::BuildPool::new(self.layer.resolver_threads(), &self.resolver_waiters)
            .map_err(DataError::resolve)
    }
}
