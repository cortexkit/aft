use super::{Event, METHOD, MODULE_ID};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;
use subc_client_rs::{CallError, CallOptions, ConsumerOptions, RouteHandle, SubcConsumer};
use subc_protocol::error_codes;
use subc_protocol::manifest::ProviderRole;
use subc_protocol::{BindIdentity, RouteTarget};
use tokio::sync::Notify;

const CAPACITY: usize = 10_000;
const BATCH_SIZE: usize = 32;
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const ROLLUP_INTERVAL: Duration = Duration::from_secs(600);

static ACTIVE: RwLock<Option<Arc<Queue>>> = RwLock::new(None);

pub(super) fn current() -> Option<Arc<Queue>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(queue) = super::testing::current() {
        return Some(queue);
    }
    ACTIVE.read().clone()
}

/// Owns the reporter for AFT's daemon registration lifetime.
pub struct Reporter {
    task: tokio::task::JoinHandle<()>,
    queue: Arc<Queue>,
}

impl Drop for Reporter {
    fn drop(&mut self) {
        let mut active = ACTIVE.write();
        if active
            .as_ref()
            .is_some_and(|queue| Arc::ptr_eq(queue, &self.queue))
        {
            *active = None;
        }
        self.task.abort();
    }
}

pub fn start(path: PathBuf) -> Option<Reporter> {
    let mut active = ACTIVE.write();
    if active.is_some() {
        return None;
    }
    let queue = Arc::new(Queue::new(CAPACITY));
    *active = Some(queue.clone());
    let task = tokio::spawn(drive(
        queue.clone(),
        DaemonRoute { path, active: None },
        INITIAL_BACKOFF,
    ));
    Some(Reporter { task, queue })
}

pub(super) struct Queue {
    // Reports are best-effort telemetry. A restart loses all queued reports.
    pending: Mutex<VecDeque<Event>>,
    available: Notify,
    capacity: usize,
    sent: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
}

impl Queue {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            available: Notify::new(),
            capacity,
            sent: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    pub(super) fn push(&self, event: Event) {
        let mut pending = self.pending.lock();
        if pending.len() == self.capacity {
            pending.pop_front();
            self.dropped.fetch_add(1, Relaxed);
        }
        pending.push_back(event);
        drop(pending);
        self.available.notify_one();
    }

    pub(super) fn pop(&self) -> Option<Event> {
        self.pending.lock().pop_front()
    }

    fn requeue(&self, event: Event) {
        let mut pending = self.pending.lock();
        if pending.len() == self.capacity {
            // The unsuccessful in-flight event is older than every queued event.
            self.dropped.fetch_add(1, Relaxed);
        } else {
            pending.push_front(event);
        }
    }

    async fn rollups(&self) {
        loop {
            tokio::time::sleep(ROLLUP_INTERVAL).await;
            let sent = self.sent.swap(0, Relaxed);
            let failed = self.failed.swap(0, Relaxed);
            let dropped = self.dropped.swap(0, Relaxed);
            if sent != 0 || failed != 0 || dropped != 0 {
                log::info!("spend usage reports: sent={sent} failed={failed} dropped={dropped}");
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Delivery {
    Sent,
    Quarantined,
    Retry,
    Refused(String),
}

pub(super) trait Route {
    fn push(&mut self, body: Vec<u8>) -> impl Future<Output = Delivery> + Send;
}

pub(super) async fn drive(queue: Arc<Queue>, route: impl Route, initial_backoff: Duration) {
    tokio::join!(queue.rollups(), deliver(&queue, route, initial_backoff));
}

async fn deliver(queue: &Queue, mut route: impl Route, initial_backoff: Duration) {
    let mut backoff = initial_backoff;
    let mut warned = HashSet::new();
    loop {
        let mut had_events = false;
        for _ in 0..BATCH_SIZE {
            let Some(event) = queue.pop() else { break };
            had_events = true;
            let body = request_body(&event);
            match route.push(body).await {
                Delivery::Sent => {
                    queue.sent.fetch_add(1, Relaxed);
                    backoff = initial_backoff;
                }
                Delivery::Quarantined => {
                    queue.failed.fetch_add(1, Relaxed);
                    backoff = initial_backoff;
                    log::warn!(
                        "spend usage redelivery quarantined: producer_ref={}",
                        event.producer_ref
                    );
                }
                Delivery::Retry => {
                    queue.failed.fetch_add(1, Relaxed);
                    queue.requeue(event);
                    tokio::time::sleep(backoff).await;
                    backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
                    break;
                }
                Delivery::Refused(code) => {
                    queue.failed.fetch_add(1, Relaxed);
                    backoff = initial_backoff;
                    if warned.insert(code.clone()) {
                        log::warn!("spend usage report rejected by Astrocyte (code={code})");
                    }
                }
            }
        }
        if had_events {
            tokio::task::yield_now().await;
        } else {
            queue.available.notified().await;
        }
    }
}

pub(super) fn request_body(event: &Event) -> Vec<u8> {
    #[derive(Serialize)]
    struct Request<'a> {
        method: &'static str,
        params: &'a Event,
    }
    // The payload contains only strings and integers; serialization is infallible.
    serde_json::to_vec(&Request {
        method: METHOD,
        params: event,
    })
    .expect("usage event is JSON serializable")
}

struct DaemonRoute {
    path: PathBuf,
    active: Option<(SubcConsumer, RouteHandle)>,
}

impl DaemonRoute {
    async fn connect(&self) -> Result<(SubcConsumer, RouteHandle), Delivery> {
        let consumer = crate::registration::connect_consumer(
            "spend_usage",
            &self.path,
            ConsumerOptions {
                call_timeout: CALL_TIMEOUT,
                reconnect_backoff: subc_client_rs::RetryBackoff {
                    max_attempts: 0,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .map_err(|_| Delivery::Retry)?;
        let listed = crate::protocol::module_list::listed_module(&consumer, MODULE_ID)
            .await
            .map_err(|_| Delivery::Retry)?;
        if !listed.is_some_and(|entry| {
            crate::protocol::catalog_presence::is_present(&entry)
                && entry.roles.iter().any(|role| {
                    matches!(role, ProviderRole::ManagementSurface { operations, .. }
                        if operations.iter().any(|operation| operation.name == METHOD))
                })
        }) {
            return Err(Delivery::Retry);
        }
        let route = consumer
            .open_route(
                RouteTarget::ManagementSurface {
                    module_id: MODULE_ID.into(),
                },
                BindIdentity::new("aft", format!("aft-spend-{}", std::process::id())),
                CallOptions {
                    timeout: CALL_TIMEOUT,
                    ..Default::default()
                },
            )
            .await
            .map_err(classify_route_open)?;
        Ok((consumer, route))
    }
}

impl Route for DaemonRoute {
    async fn push(&mut self, body: Vec<u8>) -> Delivery {
        if self.active.is_none() {
            match tokio::time::timeout(CALL_TIMEOUT, self.connect()).await {
                Ok(Ok(connection)) => self.active = Some(connection),
                Ok(Err(failure)) => return failure,
                Err(_) => return Delivery::Retry,
            }
        }
        let (consumer, route) = self.active.as_ref().expect("route opened above");
        let delivery = match consumer
            .request(
                route,
                body,
                CallOptions {
                    timeout: CALL_TIMEOUT,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(reply) => classify_reply(&reply),
            Err(error) => classify_call_error(error),
        };
        if matches!(delivery, Delivery::Retry) {
            // Same event will be retried on a fresh route after the outage cools down.
            self.active = None;
        }
        delivery
    }
}

fn classify_route_open(error: CallError) -> Delivery {
    let body = error.route_open_refusal().or_else(|| match &error {
        CallError::Module(body) => Some(body),
        _ => None,
    });
    match body {
        Some(body) if !error_codes::is_retryable_route_open(&body.code) => {
            classify_code(&body.code)
        }
        _ => Delivery::Retry,
    }
}

fn classify_call_error(error: CallError) -> Delivery {
    match crate::protocol::preserve_module_call_error(error) {
        CallError::Module(body) => classify_code(&body.code),
        _ => Delivery::Retry,
    }
}

fn classify_reply(reply: &[u8]) -> Delivery {
    let Ok(reply) = serde_json::from_slice::<Value>(reply) else {
        return Delivery::Refused("invalid_reply".into());
    };
    let result = reply.get("result").unwrap_or(&reply);
    if let Some(code) = result.pointer("/error/code").and_then(Value::as_str) {
        return classify_code(code);
    }
    match result.get("disposition").and_then(Value::as_str) {
        Some("recorded" | "exact_redelivery") => Delivery::Sent,
        Some("quarantined_redelivery") => Delivery::Quarantined,
        _ => Delivery::Refused("invalid_reply".into()),
    }
}

fn classify_code(code: &str) -> Delivery {
    match code {
        error_codes::UNKNOWN_CHANNEL
        | error_codes::STALE_ROUTE_EPOCH
        | error_codes::ROUTE_BUSY
        | error_codes::UNKNOWN_MODULE
        | error_codes::MODULE_REMOVED
        | error_codes::MODULE_RELOADING
        | error_codes::MODULE_WARMING
        | error_codes::TARGET_UNAVAILABLE
        | error_codes::MODULE_TIMEOUT => Delivery::Retry,
        // Peer messages are free-form; log only code-shaped identifiers.
        code if !code.is_empty()
            && code.len() <= 64
            && code.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
            }) =>
        {
            Delivery::Refused(code.to_owned())
        }
        _ => Delivery::Refused("unknown_refusal".into()),
    }
}

#[cfg(test)]
mod tests;
