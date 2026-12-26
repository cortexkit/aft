use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Notify;

fn request() -> Request {
    decode(br#"{"revoke_id":"rvk_42","module":"aft","grant_id":"aftg_example","granted_at_ms":1000000,"requested_at_ms":1500000}"#).unwrap()
}

#[test]
fn revoke_subjects_and_wire_names_match_the_holder_contract() {
    let names = AccountNames::derive("box_example").unwrap();
    let subjects = Subjects::new(&names);
    assert_eq!(subjects.durable, "m_aft_revokes");
    assert_eq!(
        subjects.request,
        names
            .parse_event_subject("ck.box_example.event.cingulate.grant_revoke.v1.aft")
            .unwrap()
    );
    assert_eq!(
        subjects.confirmation,
        names
            .parse_event_subject("ck.box_example.event.aft.grant_revoke_applied.v1.cingulate")
            .unwrap()
    );
    assert_eq!(request().requested_at_ms, Some(1500000));
    assert!(decode(br#"{"revoke_id":"rvk_42","module":"plexus","grant_id":"aftg_example","requested_at_ms":1500000}"#).is_none());
}

#[test]
fn grant_revoke_gate_ignores_a_drain_after_the_call_deadline() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    let deadline = Instant::now() - Duration::from_millis(1);
    gate.drained(gate.probe_time());
    assert!(!gate.wait_for_drain(Some(deadline)));
    assert!(
        gate.programs_ready(),
        "later calls may use the drained store"
    );
}

#[test]
fn grant_revoke_gate_withholds_programs_after_a_stale_probe() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    let _session = gate.session();
    gate.drained(gate.probe_time());
    assert!(gate.programs_ready());
    // A half-open connection still reports itself connected, but its probes
    // stop succeeding.
    gate.age_probe_for_test(REVOKE_PROBE_FRESHNESS + Duration::from_secs(1));
    assert!(
        !gate.programs_ready(),
        "a stale probe does not prove the reader live"
    );
    gate.probed(gate.probe_time(), (0, 0));
    assert!(gate.programs_ready());
}

#[test]
fn grant_revoke_gate_withholds_programs_after_suspend_until_a_new_probe() {
    let before = ProbeTime {
        awake: Instant::now(),
        continuous: Some(Duration::from_secs(60)),
    };
    let now = Arc::new(Mutex::new(before));
    let gate = Arc::new(Gate {
        clock: Some(Box::new({
            let now = now.clone();
            move || *now.lock()
        })),
        ..Gate::default()
    });
    let _running = gate.begin().unwrap();
    let _session = gate.session();
    gate.drained(gate.probe_time());
    let awake = Duration::from_secs(12);
    let set_now = |asleep| {
        *now.lock() = ProbeTime {
            awake: before.awake + awake,
            continuous: before.continuous.map(|time| time + awake + asleep),
        };
    };

    set_now(Duration::ZERO);
    assert!(
        gate.programs_ready(),
        "awake time still has the I/O allowance"
    );
    set_now(Duration::from_secs(10));
    assert!(
        gate.programs_ready(),
        "a single interval is within the suspend budget"
    );
    set_now(Duration::from_secs(11));
    assert!(!gate.programs_ready(), "suspend made the last probe stale");
    gate.probed(before, (0, 0));
    assert!(
        !gate.programs_ready(),
        "a pre-suspend probe cannot restore freshness"
    );
    gate.probed(gate.probe_time(), (0, 0));
    assert!(gate.programs_ready());

    now.lock().continuous = None;
    assert!(
        !gate.programs_ready(),
        "an unavailable clock cannot prove freshness"
    );
}

#[derive(Default)]
struct FakeBus {
    polled: Notify,
    undelivered: AtomicU64,
    acked: AtomicBool,
    reject_publish: AtomicBool,
    trace: Mutex<Vec<&'static str>>,
    bodies: Mutex<Vec<serde_json::Value>>,
}

impl Bus for FakeBus {
    async fn pending(&self) -> Result<(u64, usize), &'static str> {
        // Model both undelivered and delivered-but-unacknowledged revokes.
        self.polled.notify_one();
        Ok((
            self.undelivered.load(Ordering::Acquire),
            usize::from(!self.acked.load(Ordering::Acquire)),
        ))
    }

    async fn publish(&self, sequence: u64, body: Vec<u8>) -> Result<(), &'static str> {
        assert_eq!(sequence, 42);
        self.trace.lock().push("publish");
        if self.reject_publish.load(Ordering::Relaxed) {
            return Err("test outage");
        }
        self.bodies
            .lock()
            .push(serde_json::from_slice(&body).unwrap());
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn two_consecutive_probes_with_unsettled_revokes_withhold_programs() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    let _session = gate.session();
    gate.drained(gate.probe_time());
    let bus = Arc::new(FakeBus::default());
    bus.acked.store(true, Ordering::Release);
    let mut reader = FakeReader {
        bus: bus.clone(),
        redeliver: Arc::new(Notify::new()),
        delivered: true,
    };
    let pull = next(&mut reader, bus.as_ref(), &gate);
    tokio::pin!(pull);
    for (pending, ack_pending, ready) in [
        (1, false, true),
        (0, false, true),
        (1, false, true),
        (2, false, false),
        (0, false, true),
        (0, true, true),
        (0, true, false),
        (0, false, true),
        (1, false, true),
        (0, true, false),
        (0, false, true),
    ] {
        bus.undelivered.store(pending, Ordering::Release);
        bus.acked.store(!ack_pending, Ordering::Release);
        tokio::select! {
            biased;
            _ = &mut pull => panic!("the pull must stay waiting for delivery"),
            _ = bus.polled.notified() => {},
        }
        assert_eq!(
            gate.programs_ready(),
            ready,
            "pending: {pending}, ack pending: {ack_pending}"
        );
    }
}

struct FakeDelivery(Arc<FakeBus>);

impl Delivery for FakeDelivery {
    fn sequence(&self) -> u64 {
        42
    }

    async fn ack(&self) -> Result<(), &'static str> {
        self.0.trace.lock().push("ack");
        self.0.acked.store(true, Ordering::Release);
        Ok(())
    }
}

#[tokio::test]
async fn grant_revoke_with_new_body_still_revokes_by_id_before_acking() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    gate.drained(gate.probe_time());
    let bus = Arc::new(FakeBus::default());
    let event = FakeDelivery(bus.clone());
    let apply = {
        let bus = bus.clone();
        Arc::new(move |request: &Request| {
            assert_eq!(request.grant_id, "aftg_example");
            assert_eq!(request.requested_at_ms, None);
            bus.trace.lock().push("apply");
            Ok(Outcome::Revoked)
        }) as Arc<Apply>
    };
    handle_body(bus.as_ref(), &event, br#"{"module":"aft","revoke_id":"rvk_42","grant_id":"aftg_example","requested_at_ms":{"new":1}}"#, &gate, apply).await.unwrap();
    assert_eq!(*bus.trace.lock(), ["apply", "publish", "ack"]);
    assert_eq!(bus.bodies.lock()[0]["revoke_id"], "rvk_42");
}

#[tokio::test]
async fn grant_revoke_without_a_readable_grant_keeps_programs_gated_and_the_event_pending() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    gate.drained(gate.probe_time());
    assert!(gate.programs_ready());
    let bus = Arc::new(FakeBus::default());
    let event = FakeDelivery(bus.clone());
    handle_body(
        bus.as_ref(),
        &event,
        br#"{"module":"aft","revoke_id":"rvk_42","grant_id":{}}"#,
        &gate,
        Arc::new(|_| panic!("the grant ID was unreadable")),
    )
    .await
    .unwrap();
    assert!(!gate.programs_ready());
    assert!(!bus.acked.load(Ordering::Acquire));
    assert_eq!(bus.pending().await.unwrap(), (0, 1));
    assert!(bus.trace.lock().is_empty());
}

struct FakeReader {
    bus: Arc<FakeBus>,
    redeliver: Arc<Notify>,
    delivered: bool,
}

impl Pull for FakeReader {
    type Delivery = FakeDelivery;

    async fn pull(&mut self) -> Result<Self::Delivery, &'static str> {
        if self.delivered {
            return std::future::pending().await;
        }
        self.redeliver.notified().await;
        self.delivered = true;
        Ok(FakeDelivery(self.bus.clone()))
    }
}

#[tokio::test]
async fn restart_keeps_programs_gated_until_ack_pending_revoke_is_applied_and_confirmed() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    let bus = Arc::new(FakeBus::default());
    let redeliver = Arc::new(Notify::new());
    let mut reader = FakeReader {
        bus: bus.clone(),
        redeliver: redeliver.clone(),
        delivered: false,
    };
    let apply = {
        let bus = bus.clone();
        Arc::new(move |_: &Request| {
            bus.trace.lock().push("apply");
            Ok(Outcome::Revoked)
        }) as Arc<Apply>
    };
    let event = {
        let pull = next(&mut reader, bus.as_ref(), &gate);
        tokio::pin!(pull);
        tokio::select! {
            biased;
            _ = &mut pull => panic!("the delayed revoke must not have arrived"),
            _ = bus.polled.notified() => {},
        }
        assert!(
            !gate.programs_ready(),
            "zero undelivered is not yet a drain"
        );
        redeliver.notify_one();
        pull.await.unwrap()
    };
    bus.reject_publish.store(true, Ordering::Relaxed);
    assert_eq!(
        apply_and_confirm(bus.as_ref(), &event, request(), apply.clone()).await,
        Err("test outage")
    );
    assert!(!gate.programs_ready());
    assert_eq!(*bus.trace.lock(), ["apply", "publish"]);
    bus.reject_publish.store(false, Ordering::Relaxed);
    apply_and_confirm(bus.as_ref(), &event, request(), apply)
        .await
        .unwrap();
    assert_eq!(
        *bus.trace.lock(),
        ["apply", "publish", "apply", "publish", "ack"]
    );
    let body = &bus.bodies.lock()[0];
    assert_eq!(
        body,
        &serde_json::json!({"revoke_id":"rvk_42", "grant_id":"aftg_example", "outcome":"revoked", "applied_at_ms":body["applied_at_ms"]})
    );
    assert!(body["applied_at_ms"].as_i64().unwrap() >= 1500000);
    let pull = next(&mut reader, bus.as_ref(), &gate);
    tokio::pin!(pull);
    tokio::select! {
        biased;
        _ = &mut pull => panic!("no new revoke is waiting"),
        _ = bus.polled.notified() => {},
    }
    assert!(gate.programs_ready());
    assert!(!gate.hold_person());
}

#[tokio::test]
async fn losing_the_bus_after_a_drain_withholds_programs_until_a_fresh_drain() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    let bus = Arc::new(FakeBus::default());
    // Nothing is waiting on the durable: each probe reports a drained store.
    bus.acked.store(true, Ordering::Release);
    let mut reader = FakeReader {
        bus: bus.clone(),
        redeliver: Arc::new(Notify::new()),
        delivered: true,
    };
    async fn drain(reader: &mut FakeReader, bus: &FakeBus, gate: &Gate) {
        let pull = next(reader, bus, gate);
        tokio::pin!(pull);
        tokio::select! {
            biased;
            _ = &mut pull => panic!("no revoke is waiting"),
            _ = bus.polled.notified() => {},
        }
    }

    let first = gate.session();
    drain(&mut reader, &bus, &gate).await;
    assert!(gate.programs_ready());
    // The connection drops, the reader fails, or a revoke cannot be applied.
    // A revoke published meanwhile is still waiting on the durable.
    drop(first);
    assert!(!gate.programs_ready(), "saved programs need a live reader");
    assert!(
        !gate.wait_for_drain(Some(Instant::now())),
        "a drain from an earlier session does not count"
    );
    assert!(
        !gate.hold_person(),
        "folder grants keep the first drain of the process"
    );

    let _second = gate.session();
    assert!(!gate.programs_ready(), "reconnecting is not yet a drain");
    drain(&mut reader, &bus, &gate).await;
    assert!(gate.programs_ready());
}

/// One reader session over a connection, as `read` runs it: the guard lives
/// for the whole session, and the probe drains the durable once.
async fn drained_session(gate: &Gate, bus: &FakeBus, drained: &Notify) {
    let _session = gate.session();
    let mut reader = FakeReader {
        bus: Arc::new(FakeBus::default()),
        redeliver: Arc::new(Notify::new()),
        delivered: true,
    };
    let pull = next(&mut reader, bus, gate);
    tokio::pin!(pull);
    tokio::select! {
        biased;
        _ = &mut pull => panic!("no revoke is waiting"),
        _ = bus.polled.notified() => {},
    }
    drained.notify_one();
    // The pull never returns during an outage: it waits for the replacement.
    pull.await.unwrap();
    unreachable!("no revoke is waiting");
}

#[tokio::test]
async fn a_bus_outage_or_replaced_connection_withholds_programs_until_a_fresh_drain() {
    let gate = Arc::new(Gate::default());
    let _running = gate.begin().unwrap();
    let bus = FakeBus::default();
    bus.acked.store(true, Ordering::Release);
    let (state_tx, mut state) = watch::channel(ConnectionState::Connected);
    let (changes_tx, mut changes) = watch::channel(0_u64);
    let drained = Notify::new();

    {
        let lost = until_connection_lost(
            &mut state,
            &mut changes,
            drained_session(&gate, &bus, &drained),
        );
        tokio::pin!(lost);
        tokio::select! {
            _ = &mut lost => panic!("the connection is still up"),
            _ = drained.notified() => {},
        }
        assert!(gate.programs_ready());
        state_tx.send_replace(ConnectionState::Reconnecting { since_unix_ms: 1 });
        assert_eq!(lost.await, Lost::Changed);
    }
    assert!(
        !gate.programs_ready(),
        "a reconnecting bus cannot deliver revokes"
    );

    // Starting while the client still reconnects does not drain at all.
    let lost = until_connection_lost(
        &mut state,
        &mut changes,
        drained_session(&gate, &bus, &drained),
    )
    .await;
    assert_eq!(lost, Lost::Changed);
    assert!(!gate.programs_ready());

    state_tx.send_replace(ConnectionState::Connected);
    {
        let lost = until_connection_lost(
            &mut state,
            &mut changes,
            drained_session(&gate, &bus, &drained),
        );
        tokio::pin!(lost);
        tokio::select! {
            _ = &mut lost => panic!("the connection is still up"),
            _ = drained.notified() => {},
        }
        assert!(gate.programs_ready());
        // A replacement connection without an observed outage also needs a
        // fresh drain.
        changes_tx.send_replace(1);
        assert_eq!(lost.await, Lost::Changed);
    }
    assert!(!gate.programs_ready());

    drop(changes_tx);
    let lost = until_connection_lost(
        &mut state,
        &mut changes,
        drained_session(&gate, &bus, &drained),
    )
    .await;
    assert_eq!(lost, Lost::Stopped, "this client's connection watch closed");
    assert!(!gate.programs_ready());
}
