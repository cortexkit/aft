//! AFT is the only writer of its per-pin tool.views replies. ck-bus owns bucket
//! provisioning, retention and permissions; AFT attaches and reconciles its keys.
use std::{collections::HashSet, sync::Arc, time::Duration};

use cortexkit_bus_client::BusClient;
use cortexkit_bus_naming::{AccountNames, ModuleBucket, MODULE_BUCKETS};
use serde::Serialize;

use super::{backoff, Hooks, HEALTH, IO_TIMEOUT};

mod notice_ready;
pub use notice_ready::{NoticeViewsReady, PullRecord, NOTICE_VIEWS_READY};

#[derive(Default, Serialize)]
pub(super) struct ViewsHealth {
    attached: bool,
    reason: Option<&'static str>,
    writes: u64,
    skips: u64,
    #[serde(skip)]
    warned: HashSet<&'static str>,
}

pub(crate) fn declaration() -> &'static ModuleBucket {
    MODULE_BUCKETS
        .iter()
        .find(|row| row.owner == "aft" && row.name == "views")
        .expect("naming declares AFT views")
}

/// Pins include tool identity and semantics as well as the schema digest.
/// Encoding the full UTF-8 pin preserves those distinctions without KV's ':'.
pub(crate) fn key(pin: &str) -> String {
    use std::fmt::Write;
    let mut key = String::with_capacity(pin.len() * 2);
    for byte in pin.bytes() {
        write!(&mut key, "{byte:02x}").expect("write to string");
    }
    key
}

fn status(attached: bool, reason: Option<&'static str>) {
    let mut health = HEALTH.lock();
    let health = &mut health.views;
    if health.attached != attached {
        log::info!(
            "bus views KV {}",
            if attached { "attached" } else { "detached" }
        );
    }
    if let Some(reason) = reason {
        if health.warned.insert(reason) {
            log::warn!("bus views KV failure: {reason}");
        }
    }
    health.attached = attached;
    health.reason = reason;
}

pub trait Writer {
    fn get(
        &mut self,
        key: &str,
    ) -> impl std::future::Future<Output = Result<Option<bytes::Bytes>, &'static str>> + Send;

    fn put(
        &mut self,
        key: &str,
        value: Vec<u8>,
    ) -> impl std::future::Future<Output = Result<(), &'static str>> + Send;
}

struct RealWriter(async_nats::jetstream::kv::Store);
impl Writer for RealWriter {
    async fn get(&mut self, key: &str) -> Result<Option<bytes::Bytes>, &'static str> {
        self.0.get(key).await.map_err(|_| "views_get")
    }

    async fn put(&mut self, key: &str, value: Vec<u8>) -> Result<(), &'static str> {
        self.0
            .put(key, value.into())
            .await
            .map(|_| ())
            .map_err(|_| "views_put")
    }
}

pub struct Publication<'a> {
    notice_views: &'a NoticeViewsReady,
    written: HashSet<(String, blake3::Hash)>,
    skipped: HashSet<(String, blake3::Hash)>,
    verify_on_next_sync: bool,
}

impl<'a> Publication<'a> {
    pub fn new(notice_views: &'a NoticeViewsReady) -> Self {
        Self {
            notice_views,
            written: HashSet::new(),
            skipped: HashSet::new(),
            verify_on_next_sync: false,
        }
    }

    fn begin_attachment(&mut self) {
        // The same bucket name can refer to a new store after a reconnect.
        self.written.clear();
        self.verify_on_next_sync = true;
        self.notice_views.invalidate();
    }

    // Only the test-support bridge drives a sync without hooks; no test in
    // this crate calls it directly, so plain test builds leave it unused.
    #[cfg(feature = "test-support")]
    pub async fn sync_for_test(
        &mut self,
        writer: &mut impl Writer,
        values: &[(String, Vec<u8>)],
    ) -> Result<(), &'static str> {
        self.sync(writer, values).await
    }

    pub async fn sync_with_hooks(
        &mut self,
        writer: &mut impl Writer,
        hooks: Option<&Hooks>,
    ) -> Result<(), &'static str> {
        match hooks {
            Some(hooks) => self.sync(writer, (hooks.bus_snapshot)()).await,
            None => Ok(()),
        }
    }

    async fn sync(
        &mut self,
        writer: &mut impl Writer,
        values: &[(String, Vec<u8>)],
    ) -> Result<(), &'static str> {
        let notice_pins: Vec<_> = values
            .iter()
            .filter(|(pin, _)| pin.starts_with("nv1:"))
            .map(|(pin, _)| pin.clone())
            .collect();
        for (pin, bytes) in values {
            let identity = (pin.clone(), blake3::hash(bytes));
            if bytes.len() > declaration().max_value_bytes as usize {
                if pin.starts_with("nv1:") {
                    self.notice_views.fail("notice_view_oversized");
                }
                if self.skipped.insert(identity) {
                    HEALTH.lock().views.skips += 1;
                    log::warn!(
                        "bus views KV skipping oversized pin={} bytes={} cap={}",
                        key(pin),
                        bytes.len(),
                        declaration().max_value_bytes
                    );
                }
                continue;
            }
            if !self.verify_on_next_sync && self.written.contains(&identity) {
                continue;
            }
            let key = key(pin);
            let matches = self.verify_on_next_sync
                && tokio::time::timeout(IO_TIMEOUT, writer.get(&key))
                    .await
                    .map_err(|_| "views_get_timeout")??
                    .as_deref()
                    == Some(bytes.as_slice());
            if !matches {
                tokio::time::timeout(IO_TIMEOUT, writer.put(&key, bytes.clone()))
                    .await
                    .map_err(|_| "views_put_timeout")??;
                HEALTH.lock().views.writes += 1;
            }
            self.written.insert(identity);
            if pin.starts_with("nv1:")
                && notice_pins
                    .iter()
                    .all(|pin| self.written.iter().any(|(written, _)| written == pin))
            {
                self.notice_views.confirm();
            }
        }
        self.verify_on_next_sync = false;
        Ok(())
    }
}

pub(super) async fn run(client: Arc<BusClient>) {
    let names = AccountNames::derive(client.acct()).expect("issued account");
    let row = declaration();
    let bucket = names
        .module_bucket_name(row.owner, row.name)
        .expect("reviewed bucket");
    let mut changes = client.connection_changes();
    let mut publication = Publication::new(&NOTICE_VIEWS_READY);
    let mut delay = Duration::from_secs(1);
    loop {
        changes.borrow_and_update();
        let context = async_nats::jetstream::new(client.connection().client());
        match tokio::time::timeout(IO_TIMEOUT, context.get_key_value(&bucket)).await {
            Ok(Ok(store)) => {
                publication.begin_attachment();
                status(true, None);
                let mut writer = RealWriter(store);
                loop {
                    match publication
                        .sync_with_hooks(&mut writer, super::hooks())
                        .await
                    {
                        Ok(()) => {
                            delay = Duration::from_secs(1);
                        }
                        Err(reason) => {
                            invalidate_attachment(reason);
                            break;
                        }
                    }
                    tokio::select! {
                        _ = changes.changed() => { invalidate_attachment("views_connection_changed"); break; },
                        _ = tokio::time::sleep(super::readers::BACKSTOP) => {},
                    }
                }
            }
            _ => invalidate_attachment("views_attach"),
        }
        tokio::time::sleep(delay).await;
        delay = backoff(delay);
    }
}

pub(super) fn detached() {
    invalidate_attachment("bus_disconnected");
}

fn invalidate_attachment(reason: &'static str) {
    NOTICE_VIEWS_READY.invalidate();
    unavailable(reason);
}

pub(super) fn unavailable(reason: &'static str) {
    // Another bus operation can fail while the views publisher still has its
    // KV store. Only close the notice gate when the publisher must reattach.
    status(false, Some(reason));
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct RecordingWriter {
    stored: std::collections::HashMap<String, bytes::Bytes>,
    writes: Vec<(String, Vec<u8>)>,
    #[cfg(test)]
    reads: Vec<String>,
    #[cfg(test)]
    reject_put: Option<String>,
}

#[cfg(any(test, feature = "test-support"))]
impl RecordingWriter {
    pub fn writes(&self) -> &[(String, Vec<u8>)] {
        &self.writes
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Writer for RecordingWriter {
    async fn get(&mut self, key: &str) -> Result<Option<bytes::Bytes>, &'static str> {
        #[cfg(test)]
        self.reads.push(key.into());
        Ok(self.stored.get(key).cloned())
    }

    async fn put(&mut self, key: &str, value: Vec<u8>) -> Result<(), &'static str> {
        #[cfg(test)]
        if self.reject_put.as_deref() == Some(key) {
            return Err("put_not_acknowledged");
        }
        self.stored
            .insert(key.into(), bytes::Bytes::copy_from_slice(&value));
        self.writes.push((key.into(), value));
        Ok(())
    }
}
