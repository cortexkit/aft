//! Durable revocation transport. The module supplies the owning database and
//! the same task-stop behavior used by its direct revoke endpoint.
use super::{backoff, IO_TIMEOUT};
use cortexkit_bus_client::{
    BusClient, BusClientOptions, ConnectionState, EventDelivery, EventItem, EventReader,
};
use cortexkit_bus_naming::{AccountNames, EventConsumer, EventSubject, EVENT_CONSUMERS};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subc_client_rs::ConsumerOptions;
use tokio::sync::{oneshot, watch};

pub const CAPABILITY: &str = "grant-revoke/v1";
const MODULE: &str = "aft";
const CINGULATE: &str = "cingulate";
const POLL: Duration = Duration::from_secs(1);
const WAIT: Duration = Duration::from_secs(2);
/// How often a drained session asks the hub for the revoke durable's counts,
/// to prove the connection still works.
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
/// Maximum awake age of a successful probe. A half-open connection can still
/// report `Connected` while revokes wait on the hub. Three probe intervals
/// cover a keepalive probe that waits its full I/O timeout. Time spent asleep
/// is checked separately, since neither the keepalive nor the client pings
/// run during suspend.
pub const REVOKE_PROBE_FRESHNESS: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct ProbeTime {
    awake: Instant,
    continuous: Option<Duration>,
}

impl ProbeTime {
    fn fresh_at(self, now: Self) -> Option<bool> {
        let awake = now.awake.checked_duration_since(self.awake)?;
        let elapsed = now.continuous?.checked_sub(self.continuous?)?;
        let asleep = elapsed.saturating_sub(awake);
        Some(awake <= REVOKE_PROBE_FRESHNESS && asleep <= PROBE_INTERVAL)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn continuous_now() -> Option<Duration> {
    #[cfg(target_os = "linux")]
    let id = libc::CLOCK_BOOTTIME;
    // Darwin's CLOCK_MONOTONIC_RAW includes sleep; its uptime clock does not.
    #[cfg(target_os = "macos")]
    let id = libc::CLOCK_MONOTONIC_RAW;
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: the pointer is writable, and clock_gettime initializes it on success.
    let time = unsafe {
        if libc::clock_gettime(id, time.as_mut_ptr()) != 0 {
            return None;
        }
        time.assume_init()
    };
    Some(Duration::new(
        time.tv_sec.try_into().ok()?,
        time.tv_nsec.try_into().ok()?,
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn continuous_now() -> Option<Duration> {
    // Saved grants for unsandboxed program launches are only used on Linux
    // and macOS. Other platforms need a monotonic value for the reader tests.
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    Some(ORIGIN.get_or_init(Instant::now).elapsed())
}

#[derive(Default)]
struct State {
    started: bool,
    running: bool,
    /// The first drain of this process. Saved folder and file authority waits
    /// only for this one.
    drained_at: Option<Instant>,
    /// The drain of the current bus session. Saved programs are used only
    /// while the reader that drained the revokes is still connected.
    session_drained_at: Option<Instant>,
    /// When the last successful probe of this session was sent.
    probed_at: Option<ProbeTime>,
    consecutive_pending: u8,
}

/// Shared by the reader and all policy snapshots in the same AFT module.
#[derive(Default)]
pub struct Gate {
    state: Mutex<State>,
    changed: Condvar,
    #[cfg(test)]
    clock: Option<Box<dyn Fn() -> ProbeTime + Send + Sync>>,
}

#[cfg(unix)]
pub(crate) struct ProgramHandoff<'a> {
    _state: parking_lot::MutexGuard<'a, State>,
}

impl Gate {
    fn begin(self: &Arc<Self>) -> Option<Running> {
        let mut state = self.state.lock();
        if state.running {
            return None;
        }
        *state = State {
            started: true,
            running: true,
            ..State::default()
        };
        Some(Running(Arc::clone(self)))
    }

    pub fn running(&self) -> bool {
        self.state.lock().running
    }

    /// Builds without a reader preserve their existing folder and file authority.
    pub fn hold_person(&self) -> bool {
        let state = self.state.lock();
        state.started && state.drained_at.is_none()
    }

    pub fn programs_ready(&self) -> bool {
        let state = self.state.lock();
        self.ready(&state)
    }

    fn ready(&self, state: &State) -> bool {
        state.running
            && state.session_drained_at.is_some()
            && state.consecutive_pending < 2
            && state
                .probed_at
                .is_some_and(|probed| probed.fresh_at(self.probe_time()).unwrap_or(false))
    }

    /// Keep a reader disconnect from overtaking a saved door handoff. The
    /// caller takes the database lock first and never waits for a drain here.
    #[cfg(unix)]
    pub(crate) fn hold_programs(&self) -> Option<ProgramHandoff<'_>> {
        let state = self.state.lock();
        self.ready(&state)
            .then_some(ProgramHandoff { _state: state })
    }

    #[cfg(all(test, unix))]
    pub(crate) fn program_handoff_holds_gate_for_test(&self) -> bool {
        self.state.try_lock().is_none()
    }

    fn probe_time(&self) -> ProbeTime {
        #[cfg(test)]
        if let Some(clock) = &self.clock {
            return clock();
        }
        ProbeTime {
            awake: Instant::now(),
            continuous: continuous_now(),
        }
    }

    /// Call only after an ungated check failed and a gated grant could cover it.
    /// No database lock may be held while waiting.
    pub fn wait_for_drain(&self, deadline: Option<Instant>) -> bool {
        let limit = Instant::now() + WAIT;
        let limit = deadline.map_or(limit, |deadline| deadline.min(limit));
        let mut state = self.state.lock();
        while state.running && state.session_drained_at.is_none() && Instant::now() < limit {
            self.changed.wait_until(&mut state, limit);
        }
        state.running
            && state
                .session_drained_at
                .is_some_and(|drained| drained <= limit)
    }

    fn needs_drain(&self) -> bool {
        self.state.lock().session_drained_at.is_none()
    }

    fn drained(&self, probed_at: ProbeTime) {
        let mut state = self.state.lock();
        let now = Instant::now();
        state.drained_at.get_or_insert(now);
        state.session_drained_at.get_or_insert(now);
        state.probed_at = Some(probed_at);
        state.consecutive_pending = 0;
        drop(state);
        self.changed.notify_all();
    }

    /// A probe of the drained session's durable succeeded.
    fn probed(&self, probed_at: ProbeTime, pending: (u64, usize)) {
        let mut state = self.state.lock();
        if state.session_drained_at.is_some() {
            state.probed_at = Some(probed_at);
            // Allow one observation for normal delivery and acknowledgement.
            // A live connection does not prove freshness while revokes remain unsettled.
            state.consecutive_pending = if pending == (0, 0) {
                0
            } else {
                state.consecutive_pending.saturating_add(1)
            };
        }
    }

    /// Held for one bus session. However the session ends (disconnect, reader
    /// error, a revoke that could not be applied), a revoke published
    /// meanwhile may still wait on the durable, so saved programs stop until
    /// the next session drains it again.
    fn session(&self) -> Session<'_> {
        Session(self)
    }

    fn invalidate_drain(&self) {
        let mut state = self.state.lock();
        state.session_drained_at = None;
        state.probed_at = None;
        state.consecutive_pending = 0;
        drop(state);
        self.changed.notify_all();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn start_for_test(self: &Arc<Self>) -> impl Drop {
        self.begin().expect("only one test reader per app")
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn drain_for_test(&self) {
        self.drained(self.probe_time());
    }

    /// End the drained bus session, as a lost connection does. A later drain
    /// starts the next one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn end_session_for_test(&self) {
        drop(self.session());
    }

    /// Observe a published revoke that stays unapplied.
    #[cfg(feature = "test-support")]
    pub fn leave_revoke_pending_for_test(&self) {
        for _ in 0..2 {
            self.probed(self.probe_time(), (1, 0));
        }
    }

    /// Make the last successful probe `age` old, as if the connection had
    /// gone quiet since.
    #[cfg(any(test, feature = "test-support"))]
    pub fn age_probe_for_test(&self, age: Duration) {
        let mut state = self.state.lock();
        state.probed_at = state.probed_at.and_then(|probed| {
            Some(ProbeTime {
                awake: probed.awake.checked_sub(age)?,
                continuous: probed.continuous.and_then(|at| at.checked_sub(age)),
            })
        });
    }
}

struct Session<'a>(&'a Gate);

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.0.invalidate_drain();
    }
}

struct Running(Arc<Gate>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.state.lock().running = false;
        self.0.changed.notify_all();
    }
}

#[derive(Debug)]
pub struct Request {
    revoke_id: Option<String>,
    pub grant_id: String,
    pub requested_at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Revoked,
    NotFound,
    KeptRegranted,
}

#[derive(Serialize)]
struct Confirmation<'a> {
    revoke_id: &'a str,
    grant_id: &'a str,
    outcome: Outcome,
    applied_at_ms: i64,
}

type Apply = dyn Fn(&Request) -> Result<Outcome, String> + Send + Sync;

pub struct Worker(Option<oneshot::Sender<()>>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.take();
    }
}

/// Start before HELLO so the capability is advertised only with a live worker.
/// Credential issuance and the first drain must not block module attachment.
pub fn start(
    path: PathBuf,
    gate: &Arc<Gate>,
    apply: impl Fn(&Request) -> Result<Outcome, String> + Send + Sync + 'static,
) -> Option<Worker> {
    let gate = gate.clone();
    let (stop, stopped) = oneshot::channel();
    let (ready, started) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("aft-grant-revokes".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                log::warn!("grant revoke reader could not initialize its runtime");
                return;
            };
            let Some(running) = gate.begin() else { return };
            if ready.send(()).is_err() {
                return;
            }
            runtime.block_on(async {
                tokio::select! {
                    _ = stopped => {},
                    _ = run(&path, &running.0, Arc::new(apply)) => {},
                }
            });
        })
        .map_err(|error| log::warn!("grant revoke reader did not start: {error}"))
        .ok()?;
    started.recv_timeout(IO_TIMEOUT).ok()?;
    Some(Worker(Some(stop)))
}

fn consumer_row(module: &str, action: &str) -> &'static EventConsumer {
    EVENT_CONSUMERS
        .iter()
        .find(|row| {
            row.module_id == module
                && row
                    .filter_subjects
                    .iter()
                    .any(|subject| subject.split('.').nth(2) == Some(action))
        })
        .expect("bus naming declares the revoke durables")
}

fn subject(names: &AccountNames, filter: &str) -> EventSubject {
    names
        .parse_event_subject(&format!("ck.{}.{filter}", names.account()))
        .expect("literal revoke filter")
}

struct Subjects {
    request: EventSubject,
    request_filter: String,
    confirmation: EventSubject,
    durable: String,
    stream: String,
}

impl Subjects {
    fn new(names: &AccountNames) -> Self {
        let row = consumer_row(MODULE, "grant_revoke");
        let confirm = consumer_row(CINGULATE, "grant_revoke_applied")
            .filter_subjects
            .iter()
            .map(|filter| subject(names, filter))
            .find(|event| event.module == MODULE)
            .expect("Cingulate reads AFT's confirmations");
        Self {
            request: subject(names, row.filter_subjects[0]),
            request_filter: format!("ck.{}.{}", names.account(), row.filter_subjects[0]),
            confirmation: confirm,
            durable: row.durable_name().expect("reviewed durable"),
            stream: names.streams().event.clone(),
        }
    }
}

async fn run(path: &std::path::Path, gate: &Gate, apply: Arc<Apply>) {
    let mut delay = POLL;
    let consumer = loop {
        match tokio::time::timeout(
            IO_TIMEOUT,
            aft_base::registration::connect_consumer(
                "grant_revokes",
                path,
                ConsumerOptions::default(),
            ),
        )
        .await
        {
            Ok(Ok(consumer)) => break Arc::new(consumer),
            _ => log::debug!("grant revoke reader waiting for daemon consumer"),
        }
        tokio::time::sleep(delay).await;
        delay = backoff(delay);
    };
    loop {
        let mut options = BusClientOptions::new(MODULE).expect("static module id");
        options.startup_grace = Duration::ZERO;
        match tokio::time::timeout(IO_TIMEOUT, BusClient::connect(consumer.clone(), options)).await
        {
            Ok(Ok(client)) => {
                let names = AccountNames::derive(client.acct()).expect("validated bus account");
                let subjects = Subjects::new(&names);
                let mut state = client.connection_state();
                let mut changes = client.connection_changes();
                // Each pass runs one reader session. When the connection
                // changes, the pass ends and drops its `Session`, so saved
                // programs wait until the next pass drains the revokes again.
                loop {
                    let session = read(&client, &subjects, gate, &apply);
                    if until_connection_lost(&mut state, &mut changes, session).await
                        == Lost::Stopped
                        || state
                            .wait_for(|state| *state == ConnectionState::Connected)
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
                delay = POLL;
            }
            _ => log::debug!("grant revoke reader waiting for bus credentials"),
        }
        tokio::time::sleep(delay).await;
        delay = backoff(delay);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Lost {
    /// The pass ended but this client may connect again: it is reconnecting,
    /// it installed a replacement connection, or the session itself ended.
    Changed,
    /// This client's connection watches closed, so `run` connects a new client.
    Stopped,
}

/// Runs `session` until the connection it reads over changes, or until the
/// session ends on its own. While the client reconnects, a pending pull neither
/// returns nor fails, so the session would otherwise outlive the outage and
/// keep saved programs usable. Any state change seen while the session runs
/// ends it: the client reports only real changes, so even a change back to
/// `Connected` means an outage happened meanwhile. A new replacement
/// connection ends it too. Returns at once, without polling `session`, if the
/// client is not connected.
async fn until_connection_lost(
    state: &mut watch::Receiver<ConnectionState>,
    changes: &mut watch::Receiver<u64>,
    session: impl Future<Output = ()>,
) -> Lost {
    // `session` is lazy and has not been polled yet, so changes up to here
    // happened before it could drain anything.
    changes.borrow_and_update();
    if *state.borrow_and_update() != ConnectionState::Connected {
        return Lost::Changed;
    }
    tokio::select! {
        changed = state.changed() => {
            if changed.is_ok() { Lost::Changed } else { Lost::Stopped }
        }
        changed = changes.changed() => {
            if changed.is_ok() { Lost::Changed } else { Lost::Stopped }
        }
        () = session => Lost::Changed,
    }
}

async fn read(client: &BusClient, subjects: &Subjects, gate: &Gate, apply: &Arc<Apply>) {
    let mut delay = POLL;
    loop {
        // Dropped when this attempt fails, and with this whole future when
        // the connection drops.
        let session = gate.session();
        let result: Result<(), &'static str> = async {
            let mut reader = io("attach", client.event_reader(&subjects.durable)).await?;
            let bus = RealBus { client, subjects };
            loop {
                match next(&mut reader, &bus, gate).await? {
                    EventItem::Delivery(event) if event.subject == subjects.request => {
                        handle_body(&bus, &event, &event.body, gate, apply.clone()).await?;
                    }
                    EventItem::Delivery(_) => return Err("unexpected revoke subject"),
                    EventItem::Malformed(event) => {
                        gate.invalidate_drain();
                        log::warn!(
                            "leaving malformed grant revoke envelope unacknowledged: {:?}",
                            event.reason
                        );
                        // The bus does not expose a body for a malformed envelope.
                        // Leave it pending so a compatible reader can recover it.
                    }
                    _ => return Err("unexpected revoke delivery"),
                }
                delay = POLL;
            }
        }
        .await;
        drop(session);
        if let Err(reason) = result {
            log::debug!("grant revoke reader retrying: {reason}");
        }
        tokio::time::sleep(delay).await;
        delay = backoff(delay);
    }
}

fn decode(body: &[u8]) -> Option<Request> {
    #[derive(Deserialize)]
    struct Wire {
        revoke_id: String,
        module: String,
        grant_id: String,
        requested_at_ms: i64,
    }
    let wire: Wire = serde_json::from_slice(body).ok()?;
    (wire.module == MODULE && !wire.revoke_id.is_empty() && !wire.grant_id.is_empty()).then_some(
        Request {
            revoke_id: Some(wire.revoke_id),
            grant_id: wire.grant_id,
            requested_at_ms: Some(wire.requested_at_ms),
        },
    )
}

fn decode_by_grant(body: &[u8]) -> Option<Request> {
    let body: serde_json::Value = serde_json::from_slice(body).ok()?;
    let member = |key| body.get(key)?.as_str().filter(|value| !value.is_empty());
    Some(Request {
        // The subject identifies AFT, but only a matching body can confirm
        // a particular request back to Approvals.
        revoke_id: (member("module") == Some(MODULE))
            .then(|| member("revoke_id").map(str::to_owned))
            .flatten(),
        grant_id: member("grant_id")?.to_owned(),
        requested_at_ms: None,
    })
}

async fn handle_body(
    bus: &impl Bus,
    event: &impl Delivery,
    body: &[u8],
    gate: &Gate,
    apply: Arc<Apply>,
) -> Result<(), &'static str> {
    if let Some(request) = decode(body) {
        return apply_and_confirm(bus, event, request, apply).await;
    }
    gate.invalidate_drain();
    if let Some(request) = decode_by_grant(body) {
        return apply_and_confirm(bus, event, request, apply).await;
    }
    // Dropping without an acknowledgement allows redelivery after the bus's
    // ack wait and does not stop the reader from processing other revokes.
    log::warn!("leaving grant revoke with no readable grant ID unacknowledged");
    Ok(())
}

async fn io<T, E>(
    reason: &'static str,
    action: impl Future<Output = Result<T, E>>,
) -> Result<T, &'static str> {
    tokio::time::timeout(IO_TIMEOUT, action)
        .await
        .map_err(|_| reason)?
        .map_err(|_| reason)
}

trait Pull {
    type Delivery;
    async fn pull(&mut self) -> Result<Self::Delivery, &'static str>;
}

impl Pull for EventReader {
    type Delivery = EventItem;

    async fn pull(&mut self) -> Result<EventItem, &'static str> {
        self.next().await.map_err(|_| "pull")
    }
}

trait Bus {
    async fn pending(&self) -> Result<(u64, usize), &'static str>;
    async fn publish(&self, sequence: u64, body: Vec<u8>) -> Result<(), &'static str>;
}

struct RealBus<'a> {
    client: &'a BusClient,
    subjects: &'a Subjects,
}

impl Bus for RealBus<'_> {
    async fn pending(&self) -> Result<(u64, usize), &'static str> {
        let js = async_nats::jetstream::new(self.client.connection().client());
        let consumer: async_nats::jetstream::consumer::PullConsumer = io(
            "read durable counts",
            js.get_consumer_from_stream(&self.subjects.durable, &self.subjects.stream),
        )
        .await?;
        let info = consumer.cached_info();
        let filters = info
            .config
            .filter_subjects
            .iter()
            .map(String::as_str)
            .chain(
                (!info.config.filter_subject.is_empty())
                    .then_some(info.config.filter_subject.as_str()),
            );
        if !filters.eq([self.subjects.request_filter.as_str()]) {
            return Err("revoke durable filter does not match bus naming");
        }
        Ok((info.num_pending, info.num_ack_pending))
    }

    async fn publish(&self, sequence: u64, body: Vec<u8>) -> Result<(), &'static str> {
        let subject = &self.subjects.confirmation;
        // A redelivery can reuse a confirmed publish. A fresh publish of the
        // same revoke id still receives its own confirmation.
        let msg_id = format!("aft:grant-revoke-applied:{sequence}");
        io(
            "publish confirmation",
            self.client.publish_event(
                &subject.event,
                subject.version,
                subject.reader.as_deref(),
                &msg_id,
                body,
            ),
        )
        .await
        .map(|_| ())
    }
}

async fn next<P: Pull>(
    reader: &mut P,
    bus: &impl Bus,
    gate: &Gate,
) -> Result<P::Delivery, &'static str> {
    let pull = reader.pull();
    tokio::pin!(pull);
    if gate.needs_drain() {
        let probe = async {
            // Pull in parallel: an earlier process may have fetched all messages
            // already. The durable still owes us those unacknowledged deliveries.
            loop {
                let sent_at = gate.probe_time();
                if bus.pending().await? == (0, 0) {
                    return Ok::<_, &'static str>(sent_at);
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::select! {
            biased;
            delivery = &mut pull => return delivery,
            drained = probe => {
                gate.drained(drained?);
            }
        }
    }
    // While waiting for the next revoke, keep proving the connection works.
    // A failed probe ends the session, so saved programs wait for a new drain.
    let keepalive = async {
        loop {
            tokio::time::sleep(PROBE_INTERVAL).await;
            // A response buffered before suspend must not make the session
            // fresh again on wake. Use the time the request was sent.
            let sent_at = gate.probe_time();
            let pending = match bus.pending().await {
                Ok(pending) => pending,
                Err(reason) => return reason,
            };
            gate.probed(sent_at, pending);
        }
    };
    tokio::select! {
        biased;
        delivery = &mut pull => delivery,
        reason = keepalive => Err(reason),
    }
}

trait Delivery {
    fn sequence(&self) -> u64;
    async fn ack(&self) -> Result<(), &'static str>;
}

impl Delivery for EventDelivery {
    fn sequence(&self) -> u64 {
        self.stream_sequence
    }

    async fn ack(&self) -> Result<(), &'static str> {
        io("ack revoke", EventDelivery::ack(self)).await
    }
}

async fn apply_and_confirm(
    bus: &impl Bus,
    event: &impl Delivery,
    request: Request,
    apply: Arc<Apply>,
) -> Result<(), &'static str> {
    let (request, outcome, applied_at_ms) = tokio::task::spawn_blocking(move || {
        let outcome = apply(&request).map_err(|error| {
            log::warn!("could not apply grant revoke: {error}");
            "apply revoke"
        })?;
        Ok::<_, &'static str>((request, outcome, aft_db::db::call_ledger::now_ms()))
    })
    .await
    .map_err(|_| "revoke apply worker")??;
    if let Some(revoke_id) = &request.revoke_id {
        let body = serde_json::to_vec(&Confirmation {
            revoke_id,
            grant_id: &request.grant_id,
            outcome,
            applied_at_ms,
        })
        .map_err(|_| "encode confirmation")?;
        bus.publish(event.sequence(), body).await?;
    }
    event.ack().await
}

#[cfg(test)]
mod tests;
