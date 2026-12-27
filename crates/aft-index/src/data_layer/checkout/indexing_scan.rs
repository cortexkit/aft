use super::{scan, Checkout, ContentKey, ContentKind, ContentSink, Scan, ScanError};
use crate::data_layer::callgraph::resolver_pool::Waiters;
use aft_base::give_way::{indexing_requested, lower_indexing_thread};
use std::sync::OnceLock;

impl Checkout {
    pub(super) fn scan_index_build(&self, sink: &dyn ContentSink) -> Result<Scan, ScanError> {
        let policy = &self.layer.policy;
        if !indexing_requested() {
            return scan(&self.root, policy, None, sink);
        }
        // Match the ignore crate's default walk size when no cap was set.
        // The walker waits for each file's indexing, so the two pools together
        // never index more files at once than the original walk did alone.
        let threads = if policy.threads == 0 {
            std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(12)
        } else {
            policy.threads
        };
        let scheduled = IndexingSink {
            sink,
            waiters: &self.resolver_waiters,
            threads,
            pool: OnceLock::new(),
        };
        scan(&self.root, policy, None, &scheduled)
    }
}

struct IndexingSink<'a> {
    sink: &'a dyn ContentSink,
    waiters: &'a Waiters,
    threads: usize,
    pool: OnceLock<Option<rayon::ThreadPool>>,
}

impl ContentSink for IndexingSink<'_> {
    fn read(&self, path: &[u8], key: ContentKey, kind: ContentKind, bytes: &[u8]) {
        let index = || self.sink.read(path, key, kind, bytes);
        if !self.waiters.any() {
            let pool = self.pool.get_or_init(|| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(self.threads)
                    .thread_name(|n| format!("aft-index-{n}"))
                    .start_handler(|_| lower_indexing_thread())
                    .build()
                    .ok()
            });
            if let Some(pool) = pool.as_ref().filter(|_| !self.waiters.any()) {
                crate::alloc_trace::install(pool, index);
                return;
            }
        }
        index();
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::data_layer::priority_test::{priority, LOWERED};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Samples(Mutex<Vec<i32>>);

    impl ContentSink for Samples {
        fn read(&self, _: &[u8], _: ContentKey, _: ContentKind, _: &[u8]) {
            self.0.lock().unwrap().push(priority());
        }
    }

    #[test]
    fn indexing_priority_lifts_text_and_extraction_at_the_next_file() {
        let samples = Samples::default();
        let waiters = Waiters::default();
        let worker = IndexingSink {
            sink: &samples,
            waiters: &waiters,
            threads: 2,
            pool: OnceLock::new(),
        };
        let normal = priority();
        // Not compared with LOWERED: a computer may run its tests at that value.
        let file = |sink: &dyn ContentSink| {
            let bytes = b"fn main() {}";
            sink.read(b"main.rs", ContentKey::of(bytes), ContentKind::Text, bytes);
        };
        file(&samples);
        let waiting = waiters.enter();
        file(&worker);
        assert!(worker.pool.get().is_none());
        drop(waiting);
        file(&worker);
        let _waiting = waiters.enter();
        file(&worker);
        assert_eq!(
            *samples.0.lock().unwrap(),
            [normal, normal, LOWERED, normal]
        );
    }
}
