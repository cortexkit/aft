use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use aft_base::protocol::catalog_presence::capability_claim;
use parking_lot::Mutex;
use subc_client_rs::CatalogEntry;

// Longer than several catalog RPC deadlines and the first reconnect delays,
// without making an uninstall wait for the watch's five-minute backstop.
pub(super) const REMOVAL_GRACE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) enum Presence {
    #[default]
    Unknown,
    Listed {
        providers: BTreeSet<String>,
        missing_since: Option<Instant>,
    },
    Absent,
}

static PRESENCE: Mutex<Presence> = Mutex::new(Presence::Unknown);

impl Presence {
    pub(super) fn observe(
        &mut self,
        modules: Option<&[CatalogEntry]>,
        now: Instant,
    ) -> Option<Duration> {
        let Some(modules) = modules else {
            // A lost watch cannot prove removal. Keep a listed provider sticky,
            // but do not count time spent disconnected toward confirmation.
            if let Self::Listed { missing_since, .. } = self {
                *missing_since = None;
            } else {
                *self = Self::Unknown;
            }
            return None;
        };
        let mut listed = BTreeSet::new();
        let mut missing_declarations = false;
        for entry in modules {
            let id = &entry.module_id;
            match capability_claim(entry, crate::exec_remote::CAPABILITY) {
                Some(true) => {
                    listed.insert(id.clone());
                }
                Some(false) => {
                    if let Self::Listed { providers, .. } = self {
                        providers.remove(id);
                    }
                }
                // A restart can leave the module listed without its declarations.
                None if matches!(self, Self::Listed { providers, .. } if providers.contains(id)) => {
                    listed.insert(id.clone());
                }
                None => missing_declarations = true,
            }
        }
        if !listed.is_empty() {
            *self = Self::Listed {
                providers: listed,
                missing_since: None,
            };
            return None;
        }
        if let Self::Listed { missing_since, .. } = self {
            let since = *missing_since.get_or_insert(now);
            let remaining = REMOVAL_GRACE.saturating_sub(now.duration_since(since));
            if !remaining.is_zero() {
                return Some(remaining);
            }
        } else if missing_declarations {
            // Without a known provider ID, an entry missing declarations could
            // be a restarting Remote Builds module.
            *self = Self::Unknown;
            return None;
        }
        *self = Self::Absent;
        None
    }
}

pub(super) fn observe_catalog(modules: Option<&[CatalogEntry]>) -> Option<Duration> {
    PRESENCE.lock().observe(modules, Instant::now())
}

pub(super) fn known_absent() -> bool {
    #[cfg(all(test, unix))]
    if let Some(absent) = TEST_ABSENCE.get() {
        return absent;
    }
    matches!(*PRESENCE.lock(), Presence::Absent)
}

#[cfg(all(test, unix))]
thread_local! {
    static TEST_ABSENCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(all(test, unix))]
pub(super) fn with_test_presence<T>(presence: &Presence, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_ABSENCE.set(self.0);
        }
    }
    let _restore = Restore(TEST_ABSENCE.replace(Some(matches!(presence, Presence::Absent))));
    run()
}
