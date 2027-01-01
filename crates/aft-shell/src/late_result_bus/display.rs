//! Display wakes share the process-lived bus connection, never the reply path.
use aft_base::protocol::catalog_presence::{advertises, CatalogPresence};
use aft_base::protocol::module_list::ModuleList;
use cortexkit_bus_client::BusClient;
use cortexkit_role_tool_display::{
    DisplayRecordReady, DISPLAY_RECORD_READY_EVENT, DISPLAY_RECORD_READY_VERSION,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock,
};
use std::time::Duration;
use tokio::sync::Notify;

use super::{DisplayPublish, Hooks};

#[doc(hidden)]
pub fn display_claimants(modules: &[subc_client_rs::CatalogEntry]) -> impl Iterator<Item = &str> {
    modules
        .iter()
        .filter(|module| advertises(module, cortexkit_role_tool_display::TOOL_DISPLAY_CAPABILITY))
        .map(|module| module.module_id.as_str())
}

#[doc(hidden)]
pub fn declared_display(modules: &[subc_client_rs::CatalogEntry]) -> Option<String> {
    let mut claimants: Vec<_> = display_claimants(modules).collect();
    claimants.sort();
    claimants.dedup();
    (claimants.len() == 1).then(|| claimants[0].to_owned())
}

#[derive(Default)]
struct ReaderCache {
    epoch: u64,
    refreshing: bool,
    presence: CatalogPresence,
    module: Option<Option<String>>,
    notice_capable: bool,
}

#[doc(hidden)]
pub struct DisplayReader {
    pub module_id: String,
    pub notice_capable: bool,
}

impl ReaderCache {
    fn refresh(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.refreshing = true;
    }

    fn invalidate(&mut self) {
        self.refresh();
        if let Some(hooks) = super::hooks() {
            (hooks.observe_catalog)(None);
        }
        self.presence = CatalogPresence::default();
        self.module = None;
        self.notice_capable = false;
    }

    fn update(
        &mut self,
        epoch: u64,
        modules: &mut [subc_client_rs::CatalogEntry],
    ) -> Option<Duration> {
        if self.epoch == epoch {
            let refresh_after =
                super::hooks().and_then(|hooks| (hooks.observe_catalog)(Some(modules)));
            self.presence.update(modules);
            self.module = Some(declared_display(modules));
            self.notice_capable = modules.iter().any(|entry| {
                self.module.as_ref().and_then(Option::as_deref) == Some(entry.module_id.as_str())
                    && advertises(
                        entry,
                        cortexkit_role_tool_display::NOTICE_RECORD_DISPLAY_CAPABILITY,
                    )
            });
            self.refreshing = false;
            return refresh_after;
        }
        None
    }

    fn confirmed_reader(&self) -> Result<&Option<String>, subc_protocol::ErrorBody> {
        if self.refreshing {
            return Err(cortexkit_role_tool_display::not_ready());
        }
        self.module
            .as_ref()
            .ok_or_else(cortexkit_role_tool_display::not_ready)
    }

    fn for_read(
        &mut self,
        refresh: &Notify,
    ) -> Result<Option<DisplayReader>, subc_protocol::ErrorBody> {
        match self.confirmed_reader()? {
            None => {
                // A new display instance can read before its catalog update arrives.
                // Invalidate once so concurrent reads share the same refresh.
                self.refresh();
                refresh.notify_one();
                Ok(None)
            }
            Some(module_id) => Ok(Some(DisplayReader {
                module_id: module_id.clone(),
                notice_capable: self.notice_capable,
            })),
        }
    }
}

pub(super) fn notice_reader() -> Result<Option<String>, subc_protocol::ErrorBody> {
    let reader = READER.lock();
    let module = reader
        .module
        .as_ref()
        .ok_or_else(cortexkit_role_tool_display::not_ready)?;
    Ok(module.clone().filter(|_| reader.notice_capable))
}

static READER: LazyLock<parking_lot::Mutex<ReaderCache>> = LazyLock::new(Default::default);
static REFRESH_READER: Notify = Notify::const_new();

pub(super) fn invalidate_reader() {
    READER.lock().invalidate();
    super::NOTICE_AVAILABILITY.notify_waiters();
}

pub(super) fn reader() -> Result<Option<String>, subc_protocol::ErrorBody> {
    #[cfg(feature = "test-support")]
    if let Some(reader) = TEST_READER.with(|reader| reader.borrow().clone()) {
        return Ok(reader);
    }
    READER.lock().confirmed_reader().cloned()
}

pub(super) fn reader_for_read() -> Result<Option<DisplayReader>, subc_protocol::ErrorBody> {
    #[cfg(feature = "test-support")]
    if let Some(reader) = TEST_READER.with(|reader| reader.borrow().clone()) {
        return Ok(reader.map(|module_id| DisplayReader {
            module_id,
            notice_capable: false,
        }));
    }
    READER.lock().for_read(&REFRESH_READER)
}

#[cfg(feature = "test-support")]
thread_local! {
    static TEST_READER: std::cell::RefCell<Option<Option<String>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-support")]
pub(crate) fn with_test_reader<T>(reader: Option<&str>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Option<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_READER.with(|reader| *reader.borrow_mut() = self.0.take());
        }
    }
    let _restore =
        Restore(TEST_READER.with(|value| value.replace(Some(reader.map(str::to_owned)))));
    run()
}

/// The one `catalog.watch` of this process. It keeps the shared module list
/// current and tells everything that depends on the list about each change.
pub(super) async fn watch_reader(
    consumer: Arc<subc_client_rs::SubcConsumer>,
    connected: Arc<AtomicBool>,
    list: Arc<ModuleList>,
) {
    let mut delay = Duration::from_secs(1);
    loop {
        invalidate_reader();
        if connected.load(Ordering::Relaxed) {
            if let Ok(Ok(mut watch)) =
                tokio::time::timeout(super::IO_TIMEOUT, consumer.catalog_watch()).await
            {
                if let Ok(Ok(Some(event))) =
                    tokio::time::timeout(super::IO_TIMEOUT, watch.next()).await
                {
                    let watching = list.watch(event.generation);
                    loop {
                        let epoch = READER.lock().epoch;
                        // After a timer or a display read without a reader the
                        // list is usually unchanged. Then this costs a request
                        // for one module; otherwise the whole list follows it.
                        let Ok(Ok(listing)) =
                            tokio::time::timeout(2 * super::IO_TIMEOUT, list.current(&consumer))
                                .await
                        else {
                            break;
                        };
                        if !connected.load(Ordering::Relaxed) {
                            break;
                        }
                        let refresh_after =
                            READER.lock().update(epoch, &mut listing.modules.to_vec());
                        super::NOTICE_AVAILABILITY.notify_waiters();
                        let refresh_at = tokio::time::Instant::now()
                            + refresh_after.unwrap_or(Duration::from_secs(5 * 60));
                        delay = Duration::from_secs(1);
                        let changed = loop {
                            tokio::select! {
                                event = watch.next() => match event {
                                    Ok(Some(event)) => {
                                        watching.announced(event.generation);
                                        if event.generation != listing.generation {
                                            break true;
                                        }
                                    }
                                    _ => break false,
                                },
                                _ = REFRESH_READER.notified() => break true,
                                _ = tokio::time::sleep_until(refresh_at) => break true,
                            }
                        };
                        if !changed {
                            break;
                        }
                        // Keep discovery through a drain, but do not admit a
                        // display caller while a newer catalog is unread.
                        READER.lock().refresh();
                    }
                }
            }
        }
        invalidate_reader();
        tokio::time::sleep(delay).await;
        delay = super::backoff(delay);
    }
}

pub(crate) fn body(id: &str) -> Result<Vec<u8>, &'static str> {
    let notice = DisplayRecordReady::new(id);
    notice.validate().map_err(|_| "display_bus_id")?;
    serde_json::to_vec(&notice).map_err(|_| "display_bus_body")
}

pub(crate) async fn announce(
    hooks: Option<&Hooks>,
    id: String,
    pull_bytes: impl Into<Option<Vec<u8>>>,
    publish: DisplayPublish<'_>,
) -> Result<(), &'static str> {
    let hooks = hooks.ok_or("display_store_not_started")?;
    (hooks.announce)(id, pull_bytes.into(), publish).await
}

pub(crate) mod ready {
    pub trait ReadyPublisher {
        fn ready(
            &self,
            id: &str,
            bytes: Vec<u8>,
        ) -> impl std::future::Future<Output = Result<(), &'static str>> + Send;
    }
}
use ready::ReadyPublisher;

impl ReadyPublisher for BusClient {
    async fn ready(&self, id: &str, bytes: Vec<u8>) -> Result<(), &'static str> {
        tokio::time::timeout(
            super::IO_TIMEOUT,
            self.publish_event(
                DISPLAY_RECORD_READY_EVENT,
                DISPLAY_RECORD_READY_VERSION as u32,
                None,
                id,
                bytes,
            ),
        )
        .await
        .map_err(|_| "display_bus_timeout")?
        .map(|_| ())
        .map_err(|error| super::error_code(&error))
    }
}

/// How many records are announced before the bus loop turns to its other work.
const ROUND: usize = 32;

/// Announce the records that are due, at most [`ROUND`]. `true` means that more
/// may be waiting, so the caller must not wait for a signal first: signals given
/// while a record is announced count as one, however many records they stand for.
pub(crate) async fn publish_due(
    publisher: &(impl ReadyPublisher + Sync),
    hooks: Option<&Hooks>,
) -> bool {
    for _ in 0..ROUND {
        if !publish_one(publisher, hooks).await {
            return false;
        }
    }
    true
}

/// `false` when nothing was due, or when announcing failed: then every other
/// record would likely fail, too, each after its full time limit.
pub(crate) async fn publish_one(
    publisher: &(impl ReadyPublisher + Sync),
    hooks: Option<&Hooks>,
) -> bool {
    let Some(hooks) = hooks else {
        return false;
    };
    let due = (hooks.take_due_read)();
    // Let notices go first, even when the ordinary display queue is full.
    if due.as_ref().is_none_or(|(_, bytes)| bytes.is_none())
        && notice_reader().ok().flatten().is_some()
    {
        match (hooks.publish_awaited)(Box::new(|id| {
            Box::pin(async move { publisher.ready(&id, body(&id)?).await })
        }))
        .await
        {
            Ok(Some(id)) => {
                completed(hooks, &id, Ok(()));
                return true;
            }
            Ok(None) => {}
            Err(error) => {
                completed(hooks, "", Err(error));
                return false;
            }
        }
    }
    let Some((id, pull_bytes)) = due else {
        return false;
    };
    let result = announce(
        Some(hooks),
        id.clone(),
        pull_bytes,
        Box::pin(async { publisher.ready(&id, body(&id)?).await }),
    )
    .await;
    completed(hooks, &id, result);
    result.is_ok()
}

fn completed(hooks: &Hooks, id: &str, result: Result<(), &'static str>) {
    // Wake backoff is separate from Outbox::retry's push attempt budget.
    // A full store may defer a wake indefinitely without exhausting its pushes.
    (hooks.mark_read_published)(id, result.is_ok());
    let mut health = super::HEALTH.lock();
    match result {
        Ok(()) => {
            health.display_published = health.display_published.saturating_add(1);
            health.display_last_error = None;
        }
        Err(code) => {
            health.display_publish_failures = health.display_publish_failures.saturating_add(1);
            health.display_last_error = Some(code);
            if health.warned.insert(code) {
                log::warn!("display bus failure: {code}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::sync::Mutex;

    #[test]
    fn catalog_state_gates_display_reader_and_notice_capability() {
        let entry = |state: Option<&str>, notice| {
            use cortexkit_role_tool_display::{
                NOTICE_RECORD_DISPLAY_CAPABILITY, TOOL_DISPLAY_CAPABILITY,
            };
            let mut claims = vec![TOOL_DISPLAY_CAPABILITY];
            if notice {
                claims.push(NOTICE_RECORD_DISPLAY_CAPABILITY);
            }
            let mut module = serde_json::json!({"module_id":"display","roles":[],"control_ops":[],"capabilities":{"provides":claims,"requires":[]}});
            if let Some(state) = state {
                module["state"] = serde_json::json!(state);
            }
            serde_json::from_value(module).unwrap()
        };
        let mut cache = ReaderCache::default();
        let mut stopped = entry(Some("stopped"), true);
        cache.update(0, std::slice::from_mut(&mut stopped));
        assert_eq!(cache.module, Some(None));
        assert!(!cache.notice_capable);
        for state in [Some("running"), None] {
            cache.update(0, &mut [entry(state, false), stopped.clone()]);
            assert_eq!(cache.module, Some(Some("display".into())));
            assert!(
                !cache.notice_capable,
                "a stopped entry cannot supply the notice capability"
            );
            cache.update(0, &mut [entry(state, true)]);
            assert!(cache.notice_capable);
        }
        let refresh = Notify::new();
        for state in [
            Some("restarting"),
            Some("starting"),
            Some("running"),
            Some("restarting"),
        ] {
            cache.refresh();
            assert!(cache.confirmed_reader().is_err());
            assert!(cache.for_read(&refresh).is_err());
            assert!(cache.notice_capable, "refetch must not drop discovery");
            // A drain without the notice declaration still keeps the running one.
            cache.update(cache.epoch, &mut [entry(state, state == Some("running"))]);
            let reader = cache.for_read(&refresh).unwrap().unwrap();
            assert_eq!(reader.module_id, "display");
            assert!(reader.notice_capable);
            assert_eq!(refresh.notified().now_or_never(), None);
        }
        cache.update(cache.epoch, &mut [stopped]);
        assert_eq!(cache.module, Some(None));
        assert!(!cache.notice_capable);
        cache.update(cache.epoch, &mut [entry(Some("restarting"), false)]);
        assert!(
            !cache.notice_capable,
            "stopped cleared the last running entry"
        );
        cache.update(cache.epoch, &mut [entry(Some("running"), true)]);
        cache.invalidate();
        cache.update(cache.epoch, &mut [entry(Some("restarting"), false)]);
        assert!(
            !cache.notice_capable,
            "disconnect cleared the last running entry"
        );
    }

    #[test]
    fn display_reader_cache_invalidates_on_catalog_change_and_rejects_stale_refresh() {
        let module = |id: &str| {
            serde_json::from_value(serde_json::json!({
            "module_id":id,"ready":false,"roles":[],"control_ops":[],
            "capabilities":{"provides":[cortexkit_role_tool_display::TOOL_DISPLAY_CAPABILITY],"requires":[],"must_never_reach":[]}
        })).unwrap()
        };
        let mut cache = ReaderCache::default();
        cache.update(0, &mut [module("arbitrary-display")]);
        for _ in 0..100 {
            assert_eq!(cache.module, Some(Some("arbitrary-display".into())));
        }
        cache.invalidate();
        assert!(cache.module.is_none());
        cache.update(0, &mut [module("stale")]);
        assert!(
            cache.module.is_none(),
            "disconnected or superseded snapshots cannot restore authority"
        );
        cache.update(cache.epoch, &mut [module("one"), module("two")]);
        assert_eq!(cache.module, Some(None));
        cache.update(cache.epoch, &mut []);
        assert_eq!(cache.module, Some(None));
    }

    #[test]
    fn display_read_requests_one_refresh_for_a_listed_catalog_without_a_reader() {
        let refresh = Notify::new();
        let mut cache = ReaderCache::default();
        cache.update(0, &mut []);
        assert!(cache.for_read(&refresh).unwrap().is_none());
        assert_eq!(refresh.notified().now_or_never(), Some(()));

        assert!(matches!(
            cache.for_read(&refresh),
            Err(error) if error == cortexkit_role_tool_display::not_ready()
        ));
        assert_eq!(refresh.notified().now_or_never(), None);
    }

    #[test]
    fn notice_records_require_the_discovered_display_server_to_declare_its_token() {
        use cortexkit_role_tool_display::{
            NOTICE_RECORD_DISPLAY_CAPABILITY, TOOL_DISPLAY_CAPABILITY,
        };
        let module = |id: &str, provides: &[&str]| {
            serde_json::from_value(serde_json::json!({
                "module_id":id,"ready":true,"roles":[],"control_ops":[],
                "capabilities":{"provides":provides,"requires":[],"must_never_reach":[]}
            }))
            .unwrap()
        };
        let mut cache = ReaderCache::default();
        cache.update(
            0,
            &mut [
                module("display", &[TOOL_DISPLAY_CAPABILITY]),
                module("other", &[NOTICE_RECORD_DISPLAY_CAPABILITY]),
            ],
        );
        assert_eq!(cache.module, Some(Some("display".into())));
        let refresh = Notify::new();
        let reader = cache.for_read(&refresh).unwrap().unwrap();
        assert_eq!(reader.module_id, "display");
        assert!(!reader.notice_capable);
        assert_eq!(refresh.notified().now_or_never(), None);
        cache.update(
            0,
            &mut [module(
                "display",
                &[TOOL_DISPLAY_CAPABILITY, NOTICE_RECORD_DISPLAY_CAPABILITY],
            )],
        );
        assert!(cache.for_read(&refresh).unwrap().unwrap().notice_capable);
        cache.invalidate();
        assert!(!cache.notice_capable);
    }
    #[test]
    fn display_event_matches_role_wire_vector_without_reader_suffix() {
        let vector: serde_json::Value =
            serde_json::from_str(include_str!("../../fixtures/display-reads.json")).unwrap();
        let names = cortexkit_bus_naming::AccountNames::derive("box_test").unwrap();
        assert_eq!(DISPLAY_RECORD_READY_EVENT, vector["event"]["name"]);
        assert_eq!(DISPLAY_RECORD_READY_VERSION, vector["event"]["version"]);
        let subject = names
            .event_subject(
                "provider",
                DISPLAY_RECORD_READY_EVENT,
                DISPLAY_RECORD_READY_VERSION as u32,
            )
            .unwrap();
        assert_eq!(
            subject,
            format!(
                "ck.box_test.{}",
                vector["event"]["subject"].as_str().unwrap()
            )
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body("record:1").unwrap()).unwrap(),
            vector["event"]["body"]
        );
        assert_eq!(vector["event"]["headers"]["Nats-Msg-Id"], "record:1");
        assert!(body("bad id").is_err());
        assert!(serde_json::to_vec(&super::super::health()).unwrap().len() < 12 * 1024);
    }

    static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());

    static HOOKS: Hooks = Hooks {
        take_due_read: || {
            let id = QUEUE.lock().unwrap().first()?.clone();
            Some((id, Some(Vec::new())))
        },
        mark_read_published: |id, _| QUEUE.lock().unwrap().retain(|queued| queued != id),
        publish_awaited: |_| Box::pin(async { Ok(None) }),
        announce: |_, _, publish| publish,
        bus_snapshot: || &[],
        observe_catalog: |_| None,
    };

    #[derive(Default)]
    struct Bus {
        announced: Mutex<Vec<String>>,
        down: bool,
    }

    impl ReadyPublisher for Bus {
        async fn ready(&self, id: &str, _: Vec<u8>) -> Result<(), &'static str> {
            self.announced.lock().unwrap().push(id.to_owned());
            if self.down {
                return Err("bus_down");
            }
            Ok(())
        }
    }

    fn queue(records: usize) -> Vec<String> {
        let ids: Vec<_> = (0..records).map(|n| format!("{n:064x}")).collect();
        QUEUE.lock().unwrap().clone_from(&ids);
        ids
    }

    #[tokio::test]
    async fn one_signal_announces_every_record_that_is_due() {
        let bus = Bus::default();
        let ids = queue(5);
        assert!(!publish_due(&bus, Some(&HOOKS)).await);
        assert_eq!(*bus.announced.lock().unwrap(), ids);

        // A long queue leaves room for late results, and says that it isn't done.
        let bus = Bus::default();
        queue(ROUND + 1);
        assert!(publish_due(&bus, Some(&HOOKS)).await);
        assert_eq!(bus.announced.lock().unwrap().len(), ROUND);
        assert!(!publish_due(&bus, Some(&HOOKS)).await);
        assert!(QUEUE.lock().unwrap().is_empty());

        let bus = Bus {
            down: true,
            ..Default::default()
        };
        queue(3);
        assert!(!publish_due(&bus, Some(&HOOKS)).await);
        assert_eq!(bus.announced.lock().unwrap().len(), 1);
    }
}
