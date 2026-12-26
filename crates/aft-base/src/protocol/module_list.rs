//! One kept copy of the daemon's module list per daemon.
//!
//! A caller that knows its module asks the daemon for that module alone (see
//! [`listed_module`]). A caller that looks for whichever module offers a
//! capability can't name one, and the whole list is half a megabyte on a real
//! computer. Such callers share the copy kept here and read the whole list only
//! when the daemon's list has changed.
//!
//! The daemon counts every change of its list in `generation`. A reply that is
//! narrowed to one module carries that same service-wide number, read together
//! with the module's entry: checked in the published sources of `subc-daemon`
//! 0.59.2, 0.68.18 and 0.75.1, `build_catalog_body` in `src/control/catalog.rs`
//! and `catalog_module_snapshot` in `src/registry/installed_catalog.rs` (0.59.2:
//! `catalog_list_snapshot`). So a small narrowed request proves that the copy
//! is still current.
//!
//! The number starts again when the daemon restarts. The copy therefore ends
//! with the connections it was read or confirmed on, and numbers are only ever
//! compared for equality.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use subc_client_rs::{CallError, CatalogEntry, SubcConsumer};

/// How long a caller waits for another caller's answer before it asks for
/// itself, so that one stuck connection doesn't hold up the others.
const SHARE_WAIT: Duration = Duration::from_secs(2);
/// Asked for when the list names no module. An unlisted module is answered
/// with an empty list and the current generation, which is all that is needed.
const FALLBACK_MODULE: &str = "aft";

static LISTS: LazyLock<Mutex<BTreeMap<PathBuf, Arc<ModuleList>>>> = LazyLock::new(Mutex::default);

/// What the daemon lists for one module, or `None` when it doesn't list it. A
/// daemon that ignores the narrowing answers with every module, so the reply is
/// filtered here.
pub async fn listed_module(
    consumer: &SubcConsumer,
    module_id: &str,
) -> Result<Option<CatalogEntry>, CallError> {
    let reply = consumer.catalog_snapshot(Some(module_id)).await?;
    Ok(reply
        .modules
        .into_iter()
        .find(|entry| entry.module_id == module_id))
}

/// The daemon's modules at one moment.
#[derive(Clone)]
pub struct Listing {
    pub generation: u64,
    /// Every listed module, without its operations, schemas and other bulky
    /// declarations. State, capabilities and identity are kept.
    pub modules: Arc<[CatalogEntry]>,
}

/// The module list of one daemon. See the module documentation.
#[derive(Default)]
pub struct ModuleList {
    state: Mutex<State>,
    /// Held by the caller that asks the daemon while others wait for its answer.
    asking: tokio::sync::Mutex<()>,
    /// Orders the arrivals of callers and the starts of requests.
    clock: AtomicU64,
}

#[derive(Default)]
struct State {
    /// Rises whenever the copy is dropped, so that an answer that was on its way
    /// at that moment is not kept.
    era: u64,
    kept: Option<Kept>,
    watch: Option<Watch>,
    watches: u64,
}

struct Watch {
    id: u64,
    /// The newest generation that the daemon announced.
    latest: u64,
}

struct Kept {
    listing: Listing,
    proof: Proof,
    /// When the request started that read or last confirmed the copy.
    confirmed: u64,
    /// The connections the copy was read or confirmed on.
    connections: Vec<Connection>,
}

struct Connection {
    consumer: Weak<SubcConsumer>,
    epoch: u64,
}

/// The module to ask for when the copy has to be confirmed.
#[derive(Clone)]
struct Proof {
    module_id: String,
    /// The daemon run and spawn that the module belongs to. It tells a
    /// connection that never read this copy that both are of the same run.
    run: Option<DaemonRun>,
}

/// The daemon incarnation and the spawn that a catalog entry names.
type DaemonRun = (String, Option<u64>);

impl State {
    fn forget(&mut self) {
        self.era = self.era.wrapping_add(1);
        self.kept = None;
    }

    /// Drop a copy whose daemon run may have ended: one of its connections was
    /// opened again, or none of them is left.
    fn forget_after_reconnect(&mut self) {
        let Some(kept) = &mut self.kept else { return };
        let mut reopened = false;
        kept.connections
            .retain(|connection| match connection.consumer.upgrade() {
                Some(consumer) => {
                    reopened |= consumer.current_epoch() != connection.epoch;
                    true
                }
                None => false,
            });
        if reopened || kept.connections.is_empty() {
            self.forget();
        }
    }
}

impl ModuleList {
    /// The list shared by everything in this process that talks to the daemon
    /// behind `connection_file`.
    pub fn of(connection_file: &Path) -> Arc<Self> {
        Arc::clone(
            LISTS
                .lock()
                .entry(connection_file.to_path_buf())
                .or_default(),
        )
    }

    /// The kept copy if a running watch says that it is current. Costs no
    /// request. The daemon's announcement may still be on its way, so don't
    /// refuse anything because of this copy: ask [`Self::current`] first.
    pub fn watched(&self) -> Option<Listing> {
        let mut state = self.state.lock();
        state.forget_after_reconnect();
        let latest = state.watch.as_ref()?.latest;
        state
            .kept
            .as_ref()
            .map(|kept| &kept.listing)
            .filter(|listing| listing.generation == latest)
            .cloned()
    }

    /// Whether a running watch announced another generation than `generation`.
    pub fn changed_since(&self, generation: u64) -> bool {
        self.state
            .lock()
            .watch
            .as_ref()
            .is_some_and(|watch| watch.latest != generation)
    }

    /// The daemon's list as it is now. The kept copy is confirmed with a request
    /// for one module; the whole list is read only when it changed. Callers that
    /// come together share one answer.
    pub async fn current(&self, consumer: &Arc<SubcConsumer>) -> Result<Listing, CallError> {
        let arrived = self.tick();
        let _turn = tokio::time::timeout(SHARE_WAIT, self.asking.lock()).await;
        let proof = {
            let mut state = self.state.lock();
            state.forget_after_reconnect();
            // An answer to a request that started after this call is as new as
            // one that this call would ask for.
            if let Some(kept) = state.kept.as_ref().filter(|kept| kept.confirmed > arrived) {
                return Ok(kept.listing.clone());
            }
            state.kept.as_ref().map(|kept| kept.proof.clone())
        };
        if let Some(proof) = proof {
            let ask = self.ask(consumer);
            let reply = consumer.catalog_snapshot(Some(&proof.module_id)).await?;
            if reply
                .modules
                .iter()
                .any(|entry| entry.module_id != proof.module_id)
            {
                // An older daemon doesn't narrow. This is already the whole list.
                return Ok(self.keep(&ask, reply.generation, reply.modules));
            }
            let run = reply.modules.first().and_then(daemon_run);
            if let Some(listing) = self.confirm(&ask, reply.generation, &proof, run) {
                return Ok(listing);
            }
        }
        let ask = self.ask(consumer);
        let reply = consumer.catalog_snapshot(None).await?;
        Ok(self.keep(&ask, reply.generation, reply.modules))
    }

    /// Follow the daemon's announcements, starting with the generation that its
    /// `catalog.watch` reported first. One watch per process is enough.
    pub fn watch(self: &Arc<Self>, generation: u64) -> Watching {
        let mut state = self.state.lock();
        state.watches = state.watches.wrapping_add(1);
        let id = state.watches;
        state.watch = Some(Watch {
            id,
            latest: generation,
        });
        drop(state);
        Watching {
            list: Arc::clone(self),
            id,
        }
    }

    /// The connection of the watch was lost: whatever it said no longer holds.
    pub fn connection_lost(&self) {
        let mut state = self.state.lock();
        state.watch = None;
        state.forget();
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    fn ask<'a>(&self, consumer: &'a Arc<SubcConsumer>) -> Ask<'a> {
        Ask {
            era: self.state.lock().era,
            started: self.tick(),
            consumer,
            epoch: consumer.current_epoch(),
        }
    }

    /// The kept copy, if an answer for the proof module shows that it is current.
    fn confirm(
        &self,
        ask: &Ask<'_>,
        generation: u64,
        proof: &Proof,
        run: Option<DaemonRun>,
    ) -> Option<Listing> {
        let mut state = self.state.lock();
        state.forget_after_reconnect();
        if state.era != ask.era || ask.reconnected() {
            return None;
        }
        let kept = state
            .kept
            .as_mut()
            .filter(|kept| kept.listing.generation == generation)?;
        let known = kept
            .connections
            .iter()
            .any(|connection| connection.consumer.as_ptr() == Arc::as_ptr(ask.consumer));
        if !known {
            // The same number could come from another run of the daemon.
            if proof.run.is_none() || proof.run != run {
                return None;
            }
            kept.connections.push(ask.connection());
        }
        kept.confirmed = kept.confirmed.max(ask.started);
        Some(kept.listing.clone())
    }

    fn keep(&self, ask: &Ask<'_>, generation: u64, modules: Vec<CatalogEntry>) -> Listing {
        let (modules, proof) = kept_modules(modules);
        let listing = Listing {
            generation,
            modules,
        };
        let mut state = self.state.lock();
        // A request can reconnect while it runs. Its answer is then of no known
        // connection: good for this caller, not for keeping.
        let newest = state
            .kept
            .as_ref()
            .is_none_or(|kept| kept.confirmed < ask.started);
        if newest && state.era == ask.era && !ask.reconnected() {
            state.kept = Some(Kept {
                listing: listing.clone(),
                proof,
                confirmed: ask.started,
                connections: vec![ask.connection()],
            });
        }
        listing
    }
}

/// Where the list stood when a request was sent.
struct Ask<'a> {
    era: u64,
    started: u64,
    consumer: &'a Arc<SubcConsumer>,
    epoch: u64,
}

impl Ask<'_> {
    fn reconnected(&self) -> bool {
        self.consumer.current_epoch() != self.epoch
    }

    fn connection(&self) -> Connection {
        Connection {
            consumer: Arc::downgrade(self.consumer),
            epoch: self.epoch,
        }
    }
}

/// A running watch. The copy is trusted without a request only while this lives.
pub struct Watching {
    list: Arc<ModuleList>,
    id: u64,
}

impl Watching {
    /// The daemon announced `generation`.
    pub fn announced(&self, generation: u64) {
        if let Some(watch) = &mut self.list.state.lock().watch {
            if watch.id == self.id {
                watch.latest = generation;
            }
        }
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let mut state = self.list.state.lock();
        if state
            .watch
            .as_ref()
            .is_some_and(|watch| watch.id == self.id)
        {
            state.watch = None;
            state.forget();
        }
    }
}

fn daemon_run(entry: &CatalogEntry) -> Option<DaemonRun> {
    entry
        .incarnation
        .clone()
        .map(|incarnation| (incarnation, entry.spawn))
}

/// The entries without their bulk, and the module with the smallest entry to
/// ask for later. A module that names its daemon run is preferred, because it
/// can confirm the copy for a new connection too.
fn kept_modules(mut modules: Vec<CatalogEntry>) -> (Arc<[CatalogEntry]>, Proof) {
    let proof = modules
        .iter()
        .min_by_key(|entry| {
            let size = serde_json::to_vec(entry).map_or(usize::MAX, |bytes| bytes.len());
            (entry.incarnation.is_none(), size)
        })
        .map_or_else(
            || Proof {
                module_id: FALLBACK_MODULE.into(),
                run: None,
            },
            |entry| Proof {
                module_id: entry.module_id.clone(),
                run: daemon_run(entry),
            },
        );
    for entry in &mut modules {
        entry.icon = None;
        entry.provenance = None;
        entry.roles = Vec::new();
        entry.control_ops = Vec::new();
        entry.self_signals = None;
        entry.events = None;
        entry.operation_delivery = BTreeMap::new();
        entry.operation_titles = BTreeMap::new();
        entry.operation_groups = BTreeMap::new();
        entry.operation_requires = BTreeMap::new();
        entry.operation_payload = BTreeMap::new();
        entry.flow_operations = None;
        entry.operation_deferral = None;
        entry.confirm_operations = None;
        entry.routine_operations = None;
        entry.rich_ui = None;
        entry.role_declarations = BTreeMap::new();
        entry.approved_declarations = None;
        entry.requested_declarations = None;
        entry.effective_declarations = None;
        entry.hooks = None;
    }
    (modules.into(), proof)
}

#[cfg(test)]
mod tests;
