use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use aft_base::work_deadline;
use blake3::Hash;
use tree_sitter::Tree;

use super::{confirms_hdl, AftError};
use crate::parser::parse_deadline::check_work_deadline;

const TREE_BUDGET: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 1024;

pub(super) enum TreeNeeded {
    Always,
    IfConfirmed,
    Never,
}

#[derive(Default)]
pub(super) struct Cache(Mutex<State>);

pub(super) static HDL_CACHE: LazyLock<Cache> = LazyLock::new(Cache::default);

#[derive(Default)]
struct State {
    entries: HashMap<Hash, Entry>,
    order: VecDeque<Hash>,
    bytes: usize,
    in_flight: HashMap<Hash, Arc<Flight>>,
}

struct Entry {
    confirmed: bool,
    tree: Option<Tree>,
    bytes: usize,
}

#[derive(Default)]
struct Flight {
    result: Mutex<FlightResult>,
    ready: Condvar,
}

#[derive(Default)]
enum FlightResult {
    #[default]
    Parsing,
    Done(Option<(bool, Tree)>),
}

struct Leader<'a> {
    cache: &'a Cache,
    hash: Hash,
    flight: Arc<Flight>,
    result: Option<(bool, Tree)>,
}

impl Drop for Leader<'_> {
    fn drop(&mut self) {
        // Wake waiters even if parsing failed or unwound. A failure belongs to
        // the calling path and deadline, so another caller can try again.
        let mut state = self.cache.lock();
        *self.flight.result.lock().unwrap_or_else(|e| e.into_inner()) =
            FlightResult::Done(self.result.take());
        state.in_flight.remove(&self.hash);
        self.flight.ready.notify_all();
    }
}

impl Flight {
    fn wait(&self) -> Result<Option<(bool, Tree)>, AftError> {
        #[cfg(test)]
        tests::ON_WAIT.with(|slot| {
            if let Some(signal) = slot.take() {
                signal();
            }
        });
        let mut result = self.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            check_work_deadline()?;
            if let FlightResult::Done(parsed) = &*result {
                return Ok(parsed.clone());
            }
            result = if let Some(deadline) = work_deadline::current() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                self.ready
                    .wait_timeout(result, remaining)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            } else {
                self.ready.wait(result).unwrap_or_else(|e| e.into_inner())
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    thread_local! {
        pub(super) static ON_WAIT: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
    }

    #[test]
    fn systemverilog_concurrent_misses_share_a_tree_too_large_to_cache() {
        let cache = &Cache::default();
        let hash = blake3::hash(b"dense design");
        let timeout = Duration::from_secs(5);
        let (parsing, started) = mpsc::channel();
        let (joined, waiting) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let parse = || {
            crate::parser::parse_source_with_parser(
                Path::new("fixture.rs"),
                "fn fixture() {}",
                crate::parser::LangId::Rust,
            )
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                cache.get_or_parse(hash, TREE_BUDGET, TreeNeeded::Always, || {
                    parsing.send(()).unwrap();
                    proceed
                        .recv_timeout(timeout)
                        .expect("release the first parse");
                    parse()
                })
            });
            started.recv_timeout(timeout).expect("first parse started");
            let second = scope.spawn(move || {
                ON_WAIT.set(Some(Box::new(move || joined.send(()).unwrap())));
                cache.get_or_parse(hash, TREE_BUDGET, TreeNeeded::Always, || {
                    panic!("a joined request must not parse the same bytes")
                })
            });
            waiting
                .recv_timeout(timeout)
                .expect("second request joined");
            cache
                .get_or_parse(blake3::hash(b"independent"), 1, TreeNeeded::Always, parse)
                .unwrap();
            release.send(()).unwrap();
            let first = first.join().unwrap().unwrap().1.unwrap();
            let second = second.join().unwrap().unwrap().1.unwrap();
            assert_eq!(
                first.root_node().named_child(0).unwrap().id(),
                second.root_node().named_child(0).unwrap().id()
            );
        });
        assert!(cache.cached_tree(hash).is_none());
    }
}

impl Cache {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn cached_tree(&self, hash: Hash) -> Option<Tree> {
        self.lock().entries.get(&hash)?.tree.clone()
    }

    pub(super) fn cached_confirmation(&self, hash: Hash) -> Option<bool> {
        self.lock().entries.get(&hash).map(|entry| entry.confirmed)
    }

    pub(super) fn get_or_parse(
        &self,
        hash: Hash,
        source_len: usize,
        needed: TreeNeeded,
        parse: impl FnOnce() -> Result<Tree, AftError>,
    ) -> Result<(bool, Option<Tree>), AftError> {
        let mut leader = loop {
            check_work_deadline()?;
            let mut state = self.lock();
            if let Some(entry) = state.entries.get(&hash) {
                match needed {
                    TreeNeeded::Never => return Ok((entry.confirmed, None)),
                    TreeNeeded::IfConfirmed if !entry.confirmed => return Ok((false, None)),
                    _ if entry.tree.is_some() => return Ok((entry.confirmed, entry.tree.clone())),
                    _ => (),
                }
            }
            if let Some(flight) = state.in_flight.get(&hash).cloned() {
                drop(state);
                if let Some((confirmed, tree)) = flight.wait()? {
                    return Ok((confirmed, Some(tree)));
                }
            } else {
                let flight = Arc::new(Flight::default());
                state.in_flight.insert(hash, Arc::clone(&flight));
                break Leader {
                    cache: self,
                    hash,
                    flight,
                    result: None,
                };
            }
        };
        let tree = parse()?;
        let confirmed = confirms_hdl(&tree);
        let estimate =
            source_len.saturating_add(tree.root_node().descendant_count().saturating_mul(128));
        self.lock().remember(hash, estimate, confirmed, &tree);
        // Existing waiters get the tree even if the retention budget rejects
        // it. New requests are served by the bounded cache after the flight.
        leader.result = Some((confirmed, tree.clone()));
        Ok((confirmed, Some(tree)))
    }
}

impl State {
    fn remember(&mut self, hash: Hash, estimate: usize, confirmed: bool, tree: &Tree) {
        if self.entries.contains_key(&hash) {
            return;
        }
        let retain_tree = estimate <= TREE_BUDGET;
        #[cfg(feature = "test-hooks")]
        let retain_tree = retain_tree && super::parse_probe::can_retain_tree(hash, estimate);
        let bytes = if retain_tree { estimate } else { 0 };
        while self.entries.len() >= MAX_CACHE_ENTRIES || self.bytes + bytes > TREE_BUDGET {
            let oldest = self.order.pop_front().expect("cache order matches entries");
            let entry = self.entries.remove(&oldest).expect("queued entry exists");
            self.bytes -= entry.bytes;
        }
        self.bytes += bytes;
        self.order.push_back(hash);
        self.entries.insert(
            hash,
            Entry {
                confirmed,
                tree: (bytes != 0).then(|| tree.clone()),
                bytes,
            },
        );
    }
}
