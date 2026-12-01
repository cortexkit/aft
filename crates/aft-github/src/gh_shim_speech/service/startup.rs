use super::{
    key, register_managed, ColdTaskDecoder, Describe, EndNotice, GhRelay, Refusal, Registry,
    Runtime, Service, Store, SERVICES,
};
use crate::gh_shim_speech::{scope::ValidatedEnd, Code};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

static NEXT_START: AtomicU64 = AtomicU64::new(0);

pub struct StartupOwner {
    order: u64,
    alive: Mutex<bool>,
}

impl StartupOwner {
    #[doc(hidden)]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            order: NEXT_START.fetch_add(1, Ordering::Relaxed),
            alive: Mutex::new(true),
        })
    }

    #[doc(hidden)]
    pub fn retire(&self) {
        *self.alive.lock().unwrap_or_else(|error| error.into_inner()) = false;
    }

    fn claim(self: &Arc<Self>, root: &Path) {
        let mut registry = SERVICES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let alive = self.alive.lock().unwrap_or_else(|error| error.into_inner());
        registry.starts.retain(|_, owner| owner.strong_count() != 0);
        if *alive
            && registry
                .starts
                .get(root)
                .and_then(|owner| owner.upgrade())
                .is_none_or(|current| current.order <= self.order)
        {
            registry
                .starts
                .insert(root.to_path_buf(), Arc::downgrade(self));
        }
    }

    pub(super) fn publish(
        self: &Arc<Self>,
        registry: &mut Registry,
        root: &Path,
        service: &Arc<Service>,
    ) -> Option<()> {
        // The registry lock serializes startups on the root. This small
        // owner lock orders the insert against connection retirement without
        // making retirement wait for the registry or for SQLite.
        let alive = self.alive.lock().unwrap_or_else(|error| error.into_inner());
        if !*alive
            || !registry
                .starts
                .get(root)
                .is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(self)))
        {
            return None;
        }
        registry
            .services
            .insert(root.to_path_buf(), service.clone());
        Some(())
    }
}

pub(super) fn open_schema(root: &Path) -> Option<crate::db::TrackedConnection> {
    match crate::db::open(&root.join("aft.db")) {
        Ok(conn) => Some(conn),
        Err(error) => {
            log::warn!("speech authority initialization unavailable: {error}");
            None
        }
    }
}

/// A startup can use the opened store to record ends even after losing its
/// right to publish a service for this connection.
pub struct OpenedStartup {
    root: PathBuf,
    schema: Option<crate::db::TrackedConnection>,
    owner: Arc<StartupOwner>,
}

impl OpenedStartup {
    #[doc(hidden)]
    pub fn store_opened(&self) -> bool {
        self.schema.is_some()
    }

    #[doc(hidden)]
    pub fn open(root: &Path, owner: Arc<StartupOwner>, before_open: impl FnOnce()) -> Self {
        let root = key(root);
        owner.claim(&root);
        before_open();
        let schema = open_schema(&root);
        Self {
            root,
            schema,
            owner,
        }
    }

    #[doc(hidden)]
    pub fn publish(
        &mut self,
        relay: &Arc<GhRelay>,
        describe: Describe,
        generation: String,
        describe_supported: bool,
        decoder: ColdTaskDecoder,
        notice: EndNotice,
    ) -> Option<Arc<Service>> {
        register_managed(
            &self.root,
            &mut self.schema,
            Runtime::new(relay, describe, generation, describe_supported),
            Some(decoder),
            Some(notice),
            Some(&self.owner),
        )
    }

    #[doc(hidden)]
    pub fn persist_end(
        &mut self,
        proof: &ValidatedEnd,
        remaining: Duration,
    ) -> Result<(), Refusal> {
        let unavailable = || Refusal::new(Code::AuthorityUnavailable, "storage_busy");
        let connection = self.schema.as_mut().ok_or_else(unavailable)?;
        connection
            .busy_timeout(remaining)
            .map_err(|_| unavailable())?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|_| unavailable())?;
        Store::record_end_on(connection, proof)
    }
}
