use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use aft_base::give_way::{indexing_requested, lower_indexing_thread};

use crate::callgraph_store::join::ManifestJoinError;

// Leave CPU for the host's interactive work, even while a reader is waiting.
const BACKGROUND_DIVISOR: usize = 4;
const BACKGROUND_MIN: usize = 2;
const AWAITED_DIVISOR: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Priority {
    Background,
    Awaited,
}

impl Priority {
    fn threads(self, available: usize, requested: usize) -> usize {
        let cap = match self {
            Self::Background => (available / BACKGROUND_DIVISOR).max(BACKGROUND_MIN),
            Self::Awaited => available / AWAITED_DIVISOR,
        };
        // A one-core host still needs one thread; on a two-core host the
        // background minimum must not take both cores.
        cap.min(available.saturating_sub(1)).min(requested).max(1)
    }

    fn thread_count(self, requested: usize) -> usize {
        self.threads(
            std::thread::available_parallelism().map_or(1, usize::from),
            requested,
        )
    }
}

#[derive(Default)]
pub(in crate::data_layer) struct Waiters {
    count: AtomicUsize,
    #[cfg(test)]
    pool_priorities: Mutex<Vec<Priority>>,
}

impl Waiters {
    pub(in crate::data_layer) fn enter(&self) -> impl Drop + '_ {
        self.count.fetch_add(1, Ordering::Relaxed);
        Waiting(&self.count)
    }

    /// Whether a call waits now.
    pub(in crate::data_layer) fn any(&self) -> bool {
        self.count.load(Ordering::Relaxed) != 0
    }

    fn priority(&self) -> Priority {
        if self.any() {
            Priority::Awaited
        } else {
            Priority::Background
        }
    }

    pub(in crate::data_layer) fn pool_priority(&self) -> Priority {
        let priority = self.priority();
        #[cfg(test)]
        self.pool_priorities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(priority);
        priority
    }

    #[cfg(test)]
    pub(in crate::data_layer) fn take_pool_priorities(&self) -> Vec<Priority> {
        std::mem::take(
            &mut self
                .pool_priorities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The threads of a whole build. It starts with the priority its checkout
/// has then, and a call that begins to wait for the build later lifts it: from
/// the next batch on, the batches run on a pool of a waited-for build.
pub(crate) struct BuildPool {
    first: rayon::ThreadPool,
    /// `None` for a pool that never needs a lift.
    lift: Option<Lift>,
}

struct Lift {
    requested: usize,
    waiters: Arc<Waiters>,
    pool: OnceLock<Option<rayon::ThreadPool>>,
}

impl BuildPool {
    pub(in crate::data_layer) fn new(
        requested: usize,
        waiters: &Arc<Waiters>,
    ) -> Result<Self, ManifestJoinError> {
        Self::with_priority(requested, waiters, indexing_requested())
    }

    fn with_priority(
        requested: usize,
        waiters: &Arc<Waiters>,
        give_way: bool,
    ) -> Result<Self, ManifestJoinError> {
        let priority = waiters.pool_priority();
        let lowered = give_way && priority == Priority::Background;
        let first = build(priority.thread_count(requested), lowered)?;
        let lift = (priority == Priority::Background).then(|| {
            // Linux workers inherit the creator's nice value. Start the
            // awaited pool here while the coordinator is still normal.
            let pool = if lowered {
                OnceLock::from(pool(requested, Priority::Awaited).ok())
            } else {
                OnceLock::new()
            };
            Lift {
                requested,
                waiters: Arc::clone(waiters),
                pool,
            }
        });
        Ok(Self { first, lift })
    }

    pub(crate) fn awaited(requested: usize) -> Result<Self, ManifestJoinError> {
        Ok(Self {
            first: pool(requested, Priority::Awaited)?,
            lift: None,
        })
    }

    /// Runs the whole build in its first pool.
    pub(crate) fn install<R: Send>(&self, build: impl FnOnce() -> R + Send) -> R {
        crate::alloc_trace::install(&self.first, build)
    }

    /// Runs one batch of the build where [`Self::install`] runs it, or in the
    /// pool of a waited-for build while a call waits.
    pub(crate) fn batch<R: Send>(&self, batch: impl FnOnce() -> R + Send) -> R {
        let lifted = self
            .lift
            .as_ref()
            .filter(|lift| lift.waiters.any())
            .and_then(|lift| {
                lift.pool
                    .get_or_init(|| {
                        #[cfg(test)]
                        lift.waiters.pool_priority();
                        // Without it the build only stays slower.
                        pool(lift.requested, Priority::Awaited).ok()
                    })
                    .as_ref()
            });
        match lifted {
            Some(pool) => crate::alloc_trace::install(pool, batch),
            None => batch(),
        }
    }
}

pub(crate) fn pool(
    requested: usize,
    priority: Priority,
) -> Result<rayon::ThreadPool, ManifestJoinError> {
    build(
        priority.thread_count(requested),
        priority == Priority::Background && indexing_requested(),
    )
}

fn build(threads: usize, lowered: bool) -> Result<rayon::ThreadPool, ManifestJoinError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("aft-resolve-{index}"))
        .start_handler(move |_| {
            if lowered {
                lower_indexing_thread();
            }
        })
        .build()
        .map_err(|error| ManifestJoinError::Parse(error.to_string()))
}

/// Refreshes share one process-wide pool per priority, rather than starting
/// threads for every checkout. A size or scheduling change replaces the
/// cached pool; running work retains its Arc and finishes on its own workers.
pub(crate) fn engine_pool(
    requested: usize,
    priority: Priority,
) -> Result<Arc<rayon::ThreadPool>, ManifestJoinError> {
    static BACKGROUND: EnginePoolSlot = Mutex::new(None);
    static AWAITED: EnginePoolSlot = Mutex::new(None);
    let cache = match priority {
        Priority::Background => &BACKGROUND,
        Priority::Awaited => &AWAITED,
    };
    cached_pool(
        cache,
        priority.thread_count(requested),
        priority == Priority::Background && indexing_requested(),
    )
}

type EnginePoolSlot = Mutex<Option<(usize, bool, Arc<rayon::ThreadPool>)>>;

fn cached_pool(
    cache: &EnginePoolSlot,
    threads: usize,
    lowered: bool,
) -> Result<Arc<rayon::ThreadPool>, ManifestJoinError> {
    let mut slot = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((size, low, pool)) = slot.as_ref() {
        if *size == threads && *low == lowered {
            return Ok(Arc::clone(pool));
        }
    }
    let pool = Arc::new(build(threads, lowered)?);
    *slot = Some((threads, lowered, Arc::clone(&pool)));
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolver_pool_caps_background_and_awaited_builds() {
        for (available, background, awaited) in
            [(1, 1, 1), (2, 1, 1), (3, 2, 1), (8, 2, 4), (18, 4, 9)]
        {
            assert_eq!(
                Priority::Background.threads(available, available),
                background
            );
            assert_eq!(Priority::Awaited.threads(available, available), awaited);
        }
        assert_eq!(Priority::Background.threads(18, 2), 2);
        assert_eq!(Priority::Awaited.threads(18, 4), 4);
    }

    #[test]
    fn resolver_pool_priority_tracks_overlapping_waiters() {
        let waiters = Waiters::default();
        assert!(matches!(waiters.priority(), Priority::Background));
        let first = waiters.enter();
        let second = waiters.enter();
        assert!(matches!(waiters.priority(), Priority::Awaited));
        drop(first);
        assert!(matches!(waiters.priority(), Priority::Awaited));
        drop(second);
        assert!(matches!(waiters.priority(), Priority::Background));
    }

    /// A call that begins to wait once a build runs moves the build's next
    /// batches to a waited-for pool, and they go back when it stops.
    #[test]
    fn a_running_build_is_lifted_while_a_call_waits() {
        let waiters = Arc::new(Waiters::default());
        let build = BuildPool::with_priority(2, &waiters, false).unwrap();
        build.install(|| {
            let own = std::thread::current().id();
            let batch = || build.batch(|| std::thread::current().id());
            assert_eq!(batch(), own);
            let waiting = waiters.enter();
            assert_ne!(batch(), own);
            assert_ne!(batch(), own);
            drop(waiting);
            assert_eq!(batch(), own);
        });
        assert_eq!(
            waiters.take_pool_priorities(),
            [Priority::Background, Priority::Awaited]
        );
    }

    #[test]
    fn resolver_pool_cache_shares_workers_until_the_size_changes() {
        let cache = Mutex::new(None);
        let get = |size| cached_pool(&cache, size, false).unwrap();
        let first = get(1);
        assert!(Arc::ptr_eq(&first, &get(1)));
        let second = get(2);
        assert_eq!(second.current_num_threads(), 2);
        assert_eq!(first.current_num_threads(), 1);
        assert!(Arc::ptr_eq(&second, &get(2)));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn indexing_priority_replaces_the_resolver_pool_and_lifts_awaited_batches() {
        use crate::data_layer::priority_test::{priority, LOWERED};

        let cache = Mutex::new(None);
        let get = |low| cached_pool(&cache, 1, low).unwrap();
        let first = get(false);
        let normal = first.install(priority);
        assert_ne!(normal, LOWERED);
        let low = get(true);
        assert!(!Arc::ptr_eq(&first, &low));
        assert_eq!(low.install(priority), LOWERED);
        assert_eq!(get(false).install(priority), normal);
        assert_eq!(low.install(priority), LOWERED, "old workers stay lowered");

        let waiters = Arc::new(Waiters::default());
        let build = BuildPool::with_priority(2, &waiters, true).unwrap();
        build.install(|| {
            assert_eq!(build.batch(priority), LOWERED);
            let waiting = waiters.enter();
            assert_eq!(build.batch(priority), normal);
            drop(waiting);
            assert_eq!(build.batch(priority), LOWERED);
        });
        let _waiting = waiters.enter();
        let awaited = BuildPool::with_priority(2, &waiters, true).unwrap();
        assert_eq!(awaited.install(|| awaited.batch(priority)), normal);
    }
}
