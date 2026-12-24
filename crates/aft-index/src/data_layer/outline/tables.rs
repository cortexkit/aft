//! Symbol tables taken from content records, shared by every checkout in
//! the process.
//!
//! Records are keyed by content, so the worktrees of a repository whose
//! files hold the same bytes read the same records. The first checkout to
//! decode a record's outline lists the table here; a later checkout whose
//! file holds those bytes takes the same table instead of reading and
//! decoding the record again, and holds it rather than a copy.
//!
//! Every table a symbol cache took from here stays listed here, weakly, for
//! as long as any cache holds it, so its memory is counted once, here, and
//! not by each cache (see [`ContentSymbols::shared`]). Beyond
//! those, the most recently used tables are held here too, up to
//! [`KEPT_BYTES`], so a checkout bound again after its cache was cleared,
//! or a worktree bound after its siblings' caches were, still finds them.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use aft_store::content::RecordKey;

use crate::parser::ContentSymbols;
use crate::symbols::Symbol;

/// The most bytes of tables held here for later binds, on top of those
/// some symbol cache holds: about three repositories' tables (AFT's own
/// come to about 16 MiB).
const KEPT_BYTES: u64 = 64 << 20;

struct Slot {
    table: Weak<ContentSymbols>,
    /// The estimated size of the table's symbols, as a symbol cache
    /// estimates it.
    bytes: u64,
    /// The tick of its last use; while the table is held for later binds,
    /// its key in [`State::kept`].
    used: u64,
}

#[derive(Default)]
struct State {
    slots: HashMap<RecordKey, Slot>,
    /// The tables held for later binds, oldest use first.
    kept: BTreeMap<u64, (RecordKey, Arc<ContentSymbols>, u64)>,
    kept_bytes: u64,
    tick: u64,
    /// How many slots there were after the last sweep of those whose table
    /// is gone.
    swept_at: usize,
    hits: u64,
    misses: u64,
}

impl State {
    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Holds `table` for later binds as used at `now`, moving it from its
    /// place at `previous` when it was held already, and lets go of the
    /// least recently used tables past the budget.
    fn keep(
        &mut self,
        previous: Option<u64>,
        now: u64,
        key: RecordKey,
        table: &Arc<ContentSymbols>,
        bytes: u64,
        budget: u64,
    ) {
        match previous.and_then(|previous| self.kept.remove(&previous)) {
            Some(held) => {
                self.kept.insert(now, held);
            }
            None => {
                self.kept.insert(now, (key, Arc::clone(table), bytes));
                self.kept_bytes = self.kept_bytes.saturating_add(bytes);
            }
        }
        while self.kept_bytes > budget {
            let Some((_, (_, _, bytes))) = self.kept.pop_first() else {
                break;
            };
            self.kept_bytes = self.kept_bytes.saturating_sub(bytes);
        }
    }

    /// Forgets the slots whose table nothing holds any more, once there are
    /// twice as many slots as after the last sweep.
    fn sweep_when_due(&mut self) {
        if self.slots.len() < self.swept_at.max(1024).saturating_mul(2) {
            return;
        }
        self.slots.retain(|_, slot| slot.table.strong_count() > 0);
        self.swept_at = self.slots.len();
    }
}

/// The process's shared symbol tables.
#[doc(hidden)]
pub struct Tables {
    state: Mutex<State>,
    budget: u64,
}

/// What the shared tables hold, for the memory census.
#[doc(hidden)]
pub struct TableStats {
    /// Tables some symbol cache, or this one for later binds, holds.
    pub(crate) tables: u64,
    /// Their estimated bytes, with the bookkeeping that lists them.
    #[doc(hidden)]
    pub bytes: u64,
    pub(crate) keep_set_payload_bytes: u64,
    pub(crate) keep_set_budget_bytes: u64,
    /// Payload alive only because a cache or an in-flight reader holds it.
    pub(crate) live_outside_keep_set_payload_bytes: u64,
    pub(crate) registry_bookkeeping_bytes: u64,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
}

/// The process's shared symbol tables.
#[doc(hidden)]
pub fn shared() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| Tables::new(KEPT_BYTES))
}

impl Tables {
    fn new(budget: u64) -> Self {
        Self {
            state: Mutex::new(State::default()),
            budget,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The table of the record under `key`, when some checkout of the
    /// process took it from that record and it is still held.
    pub(super) fn get(&self, key: RecordKey) -> Option<Arc<ContentSymbols>> {
        #[cfg(any(test, all(unix, feature = "test-support")))]
        if sharing_off() {
            return None;
        }
        let mut state = self.lock();
        let now = state.next_tick();
        let found = state.slots.get_mut(&key).and_then(|slot| {
            let table = slot.table.upgrade()?;
            let previous = std::mem::replace(&mut slot.used, now);
            Some((table, slot.bytes, previous))
        });
        let Some((table, bytes, previous)) = found else {
            state.misses += 1;
            return None;
        };
        state.hits += 1;
        state.keep(Some(previous), now, key, &table, bytes, self.budget);
        Some(table)
    }

    /// Lists `symbols`, the table taken from the record under `key`, with
    /// the size and hash of the content they describe, for every checkout of
    /// the process. Returns the table a symbol cache
    /// should hold, which is one already listed for `key` when there is
    /// one. Its memory is counted here.
    pub(super) fn share(
        &self,
        key: RecordKey,
        mut symbols: Vec<Symbol>,
        size: u64,
        content_hash: blake3::Hash,
    ) -> Arc<ContentSymbols> {
        #[cfg(any(test, all(unix, feature = "test-support")))]
        if sharing_off() {
            return ContentSymbols::private(Arc::new(symbols), size, content_hash);
        }
        let mut state = self.lock();
        let now = state.next_tick();
        let listed = state.slots.get_mut(&key).and_then(|slot| {
            let table = slot.table.upgrade()?;
            let previous = std::mem::replace(&mut slot.used, now);
            Some((table, slot.bytes, previous))
        });
        if let Some((table, bytes, previous)) = listed {
            state.keep(Some(previous), now, key, &table, bytes, self.budget);
            return table;
        }
        // A decoded table was collected without knowing its length, so it can
        // have room for nearly twice its symbols, and it is held for as long
        // as any checkout with this content is bound.
        symbols.shrink_to_fit();
        let bytes = crate::parser::symbols_estimated_bytes(&symbols);
        let table = ContentSymbols::shared(Arc::new(symbols), size, content_hash);
        state.slots.insert(
            key,
            Slot {
                table: Arc::downgrade(&table),
                bytes,
                used: now,
            },
        );
        state.keep(None, now, key, &table, bytes, self.budget);
        state.sweep_when_due();
        table
    }

    /// What the tables hold now, or `None` while another thread holds them.
    #[doc(hidden)]
    pub fn stats(&self) -> Option<TableStats> {
        let state = self.state.try_lock().ok()?;
        let (tables, table_bytes) = state
            .slots
            .values()
            .filter(|slot| slot.table.strong_count() > 0)
            .fold((0u64, 0u64), |(tables, bytes), slot| {
                (tables + 1, bytes.saturating_add(slot.bytes))
            });
        let bookkeeping = state.slots.capacity()
            * (std::mem::size_of::<RecordKey>() + std::mem::size_of::<Slot>())
            // A slot keeps its table's own allocation, not the symbols.
            + state.slots.len() * ContentSymbols::OWN_BYTES
            + state.kept.len()
                * (std::mem::size_of::<u64>()
                    + std::mem::size_of::<(RecordKey, Arc<ContentSymbols>, u64)>());
        Some(TableStats {
            tables,
            bytes: table_bytes.saturating_add(bookkeeping as u64),
            keep_set_payload_bytes: state.kept_bytes,
            keep_set_budget_bytes: self.budget,
            // A kept table always has a strong reference. Subtract its
            // payload even when a reader also holds it, to count it once.
            live_outside_keep_set_payload_bytes: table_bytes.saturating_sub(state.kept_bytes),
            registry_bookkeeping_bytes: bookkeeping as u64,
            hits: state.hits,
            misses: state.misses,
        })
    }
}

#[cfg(any(test, all(unix, feature = "test-support")))]
thread_local! {
    /// Set by [`without_sharing`] on this thread.
    static SHARING_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(any(test, all(unix, feature = "test-support")))]
fn sharing_off() -> bool {
    SHARING_OFF.with(std::cell::Cell::get)
}

/// Runs `work` on this thread as if no table were shared: nothing is
/// found here and nothing is listed, as before tables were shared.
#[cfg(all(any(test, feature = "test-support"), unix))]
#[doc(hidden)]
pub fn without_sharing<T>(work: impl FnOnce() -> T) -> T {
    SHARING_OFF.with(|off| off.set(true));
    let result = work();
    SHARING_OFF.with(|off| off.set(false));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_store::ids::ContentKey;

    fn key(index: u32) -> RecordKey {
        RecordKey::new(
            ContentKey::of(format!("content {index}").as_bytes()),
            "rust",
            "v1",
        )
    }

    fn table(index: u32) -> Vec<Symbol> {
        vec![Symbol {
            name: format!("item_{index}"),
            kind: crate::symbols::SymbolKind::Function,
            range: crate::symbols::Range {
                start_line: 0,
                start_col: 0,
                end_line: 1,
                end_col: 1,
            },
            signature: None,
            scope_chain: Vec::new(),
            exported: true,
            parent: None,
        }]
    }

    /// A table is found while a cache holds it, or while it is among the
    /// most recently used within the budget, and only then.
    #[test]
    fn tables_live_while_held_or_recently_used() {
        let one = crate::parser::symbols_estimated_bytes(&table(0));
        let tables = Tables::new(2 * one);
        let hash = blake3::hash(b"bytes");
        let held = tables.share(key(0), table(0), 5, hash);
        // A second share of the same record gives the listed table.
        let again = tables.share(key(0), table(0), 5, hash);
        assert!(Arc::ptr_eq(&held, &again));
        drop(again);
        tables.share(key(1), table(1), 5, hash);
        tables.share(key(2), table(2), 5, hash);
        // Past the budget the oldest kept table goes, but a cache holds it.
        let found = tables.get(key(0)).expect("a held table is found");
        assert!(Arc::ptr_eq(&found, &held));
        assert_eq!((found.size, found.content_hash), (5, hash));
        drop((found, held));
        tables.share(key(3), table(3), 5, hash);
        tables.share(key(4), table(4), 5, hash);
        assert!(tables.get(key(0)).is_none(), "nothing holds it any more");
        assert!(tables.get(key(4)).is_some());
        let stats = tables.stats().unwrap();
        assert_eq!(stats.tables, 2);
        assert_eq!(stats.keep_set_payload_bytes, 2 * one);
    }

    #[test]
    fn a_shared_table_keeps_no_spare_capacity() {
        let tables = Tables::new(u64::MAX);
        let mut symbols = Vec::with_capacity(64);
        symbols.extend(table(0));
        symbols.extend(table(1));
        let held = tables.share(key(0), symbols, 5, blake3::hash(b"bytes"));
        assert_eq!((held.symbols.len(), held.symbols.capacity()), (2, 2));
    }

    #[test]
    fn memory_census_separates_symbol_table_payload_and_bookkeeping() {
        let one = crate::parser::symbols_estimated_bytes(&table(0));
        let tables = Tables::new(one);
        let hash = blake3::hash(b"bytes");
        let reader_hold = tables.share(key(0), table(0), 5, hash);
        tables.share(key(1), table(1), 5, hash);

        let stats = tables.stats().unwrap();
        assert_eq!(stats.tables, 2);
        assert_eq!(stats.keep_set_budget_bytes, one);
        assert_eq!(stats.keep_set_payload_bytes, one);
        assert_eq!(stats.live_outside_keep_set_payload_bytes, one);
        assert!(stats.registry_bookkeeping_bytes > 0);
        assert_eq!(stats.bytes, 2 * one + stats.registry_bookkeeping_bytes);

        drop(reader_hold);
        let dropped = tables.stats().unwrap();
        assert_eq!(dropped.tables, 1);
        assert_eq!(dropped.keep_set_payload_bytes, one);
        assert_eq!(dropped.live_outside_keep_set_payload_bytes, 0);
        assert_eq!(
            dropped.registry_bookkeeping_bytes,
            stats.registry_bookkeeping_bytes
        );
        assert_eq!(dropped.bytes, stats.bytes - one);
    }
}
