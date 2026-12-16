use crate::subc::test_support::{route_identity, test_root};
use aft_base::protocol::{ConfigureWarningsFrame, PushFrame, StatusChangedFrame};
#[cfg(unix)]
use aft_subc::testing::control_flags;
use aft_subc::testing::{
    health_status::{push::*, DispatchPathMetrics},
    route_key,
};
use serde_json::{json, Value};
#[cfg(unix)]
use std::collections::HashSet;
use std::{collections::HashMap, sync::atomic::AtomicU64};
#[cfg(unix)]
use subc_protocol::{Frame, FrameType};
use tokio::sync::mpsc;

#[cfg(unix)]
fn busy_status(error_bytes: usize, done: usize) -> StatusChangedFrame {
    use aft_engine::test_bridge::bash_remote::{
        bash_background::push_projection_fixture::busy_root, BusyRootTestExt as _,
    };
    let fixture = busy_root();
    let mut snapshot = aft_engine::test_bridge::display_data::project_status(
        fixture.ctx(),
        fixture.ctx().build_status_snapshot(),
    );
    snapshot["semantic_index"]["error"] = json!("e".repeat(error_bytes));
    snapshot["semantic_index"]["entries_done"] = json!(done);
    StatusChangedFrame::new(None, snapshot)
}

#[cfg(unix)]
#[test]
fn status_push_serialized_backstop_preserves_fresh_counts() {
    let (_dir, root) = test_root("status-byte-backstop");
    let (routes, roots) = progress_routes(&root, 1);
    let (tx, mut rx) = mpsc::channel(8);
    let mut frame = busy_status(100_000, 41_234);
    frame.snapshot["storage_refusals"]=json!((0..8).map(|i|json!({"code":"unsupported_persisted_format","store":"search_index","path":format!("/root/cache-{i}"),"found":99,"supported":1,"message":"unreadable artifact"})).collect::<Vec<_>>());
    frame.snapshot["storage_refusals_total"] = json!(19);
    frame.snapshot["storage_refusals_omitted"] = json!(11);
    frame.snapshot["storage_refusals_unattributed"] = json!(7);
    frame.snapshot["degraded"] = json!(true);
    let metrics = DispatchPathMetrics::new();
    let first = crate::status_push::bounded_body(&frame);
    assert_eq!(
        first.bytes,
        crate::status_push::bounded_body(&frame).bytes,
        "compaction must be deterministic"
    );
    fan_out_lossy_push_frame(
        &tx,
        &metrics,
        &routes,
        &roots,
        &root,
        &PushFrame::StatusChanged(frame),
    );
    let body = rx.try_recv().expect("an oversized status must still emit");
    assert!(
        body.body().len() <= 16 * 1024,
        "complete status body exceeds 16 KiB: {}",
        body.body().len()
    );
    let value: Value = serde_json::from_slice(body.body()).unwrap();
    assert_eq!(value["snapshot"]["semantic_index"]["entries_done"], 41_234);
    assert_eq!(value["snapshot"]["storage_refusals_total"], 19);
    assert_eq!(value["snapshot"]["storage_refusals_omitted"], 19);
    assert_eq!(value["snapshot"]["storage_refusals_unattributed"], 7);
    assert_eq!(value["snapshot"]["degraded"], true);
    assert_eq!(value["snapshot"]["push_details"]["omitted"], true);
    assert_eq!(value["snapshot"]["push_details"]["read"], "status");
    assert_eq!(
        metrics.snapshot(&HashMap::new())["writer"]["status_push_compacted_total"],
        1
    );
}

#[cfg(unix)]
#[test]
fn status_push_forty_five_and_ninety_recipients_obey_turn_budget() {
    for count in [45, 90] {
        let (_dir, root) = test_root("status-turn-budget");
        let (routes, roots) = progress_routes(&root, count);
        let (tx, mut rx) = mpsc::channel(256);
        let mut pending = StatusPushes::default();
        let frame = busy_status(12 * 1024, 42_000);
        assert!(
            serde_json::to_vec(&frame).unwrap().len() <= 16 * 1024,
            "fixture must exercise the aggregate bound without invoking the body cap"
        );
        pending.queue(root.clone(), None, frame);
        let metrics = DispatchPathMetrics::new();
        let mut seen = HashSet::new();
        for _ in 0..4 {
            pending.drain_turn(&tx, &metrics, &routes, &roots);
            let mut wire_bytes = 0;
            while let Ok(frame) = rx.try_recv() {
                wire_bytes += frame.body().len() + subc_protocol::HEADER_LEN;
                assert!(
                    seen.insert(frame.header.channel),
                    "no route deduplication or duplicate delivery"
                );
            }
            assert!(
                wire_bytes <= 1024 * 1024,
                "{count} recipients exceeded 1 MiB in one turn: {wire_bytes}"
            );
            if pending.pending.is_empty() {
                break;
            }
        }
        assert_eq!(
            seen.len(),
            usize::from(count),
            "every route must receive the fresh state, including deferred recipients"
        );
        assert!(pending.pending.is_empty());
        let limited = metrics.snapshot(&HashMap::new())["writer"]
            ["status_push_aggregate_limited_total"]
            .as_u64()
            .unwrap();
        assert_eq!(
            limited > 0,
            count == 90,
            "aggregate backstop must be visible in health"
        );
    }
}

#[cfg(unix)]
#[test]
fn status_push_full_writer_retains_only_latest_pending_state() {
    let (_dir, root) = test_root("status-pending-latest");
    let (routes, roots) = progress_routes(&root, 1);
    let (tx, mut rx) = mpsc::channel(1);
    let metrics = DispatchPathMetrics::new();
    let blocker = Frame::build(FrameType::Ping, control_flags(), 0, 0, 1, Vec::new()).unwrap();
    assert!(try_enqueue_writer_frame(&tx, &metrics, blocker).is_enqueued());
    let mut pending = StatusPushes::default();
    pending.queue(root.clone(), None, busy_status(0, 1));
    pending.queue(root.clone(), None, busy_status(0, 2));
    pending.drain_turn(&tx, &metrics, &routes, &roots);
    assert_eq!(
        pending.pending.len(),
        1,
        "full writer must retain latest status rather than dropping it"
    );
    assert_eq!(rx.try_recv().unwrap().header.ty, FrameType::Ping);
    pending.queue(root, None, busy_status(0, 3));
    pending.drain_turn(&tx, &metrics, &routes, &roots);
    let frame = rx.try_recv().unwrap();
    let value: Value = serde_json::from_slice(frame.body()).unwrap();
    assert_eq!(value["snapshot"]["semantic_index"]["entries_done"], 3);
    assert!(pending.pending.is_empty());
}

#[cfg(unix)]
#[test]
fn status_push_backstop_counts_json_escaping_not_raw_text() {
    let mut frame = busy_status(0, 43_210);
    frame.snapshot["semantic_index"]["error"] = json!("\u{0000}".repeat(12_000));
    let body = crate::status_push::bounded_body(&frame);
    assert!(
        body.compacted,
        "a raw string below 16 KiB can exceed the serialized budget"
    );
    assert!(body.bytes.len() <= 16 * 1024);
    let decoded: Value = serde_json::from_slice(&body.bytes).unwrap();
    assert_eq!(
        decoded["snapshot"]["semantic_index"]["entries_done"],
        43_210
    );
    assert_eq!(decoded["snapshot"]["push_details"]["read"], "status");
}

#[test]
fn root_broadcast_pressure_counts_large_status_and_warnings() {
    let (_dir, root) = test_root("subc-broadcast-pressure");
    let (routes, roots) = progress_routes(&root, 50);
    let (tx, _rx) = mpsc::channel(128);
    let metrics = DispatchPathMetrics::new();
    let status = PushFrame::StatusChanged(StatusChangedFrame::new(
        None,
        json!({"detail": "x".repeat(30_000)}),
    ));
    let warnings = PushFrame::ConfigureWarnings(ConfigureWarningsFrame::new(
        "/repo",
        vec![json!({"hint": "x".repeat(30_000)})],
    ));
    let result = fan_out_lossy_push_frame(&tx, &metrics, &routes, &roots, &root, &status);
    assert_eq!(result.sent_frames, 50);
    let result = fan_out_reliable_push_frame(
        &tx,
        &metrics,
        &routes,
        &roots,
        &SessionIdentities::default(),
        &mut HashMap::new(),
        &mut PushBuffer::default(),
        &root,
        &warnings,
        None,
    );
    assert_eq!(result.sent_frames, 50);
    assert_eq!(
        metrics.snapshot(&HashMap::new())["writer"]["root_broadcast_over_1mib_total"],
        2
    );
}

#[test]
fn status_push_merges_overflow_created_during_channel_drain() {
    let (_dir, root) = test_root("status-overflow-race");
    let (routes, roots) = progress_routes(&root, 1);
    let (tx, mut rx) = mpsc::channel(8);
    let metrics = DispatchPathMetrics::new();
    let mut statuses = StatusPushes::default();
    let (lossy_tx, mut lossy_rx) = mpsc::channel(1);
    let overflow = LossyOverflow::default();
    let sequence = AtomicU64::new(0);
    let emit = |seq| {
        enqueue_lossy_push_frame(
            &lossy_tx,
            &overflow,
            &sequence,
            root.clone(),
            status_frame(seq),
        );
    };
    emit(0);
    let mut receives = 0;
    let batch = drain_lossy_push_batch_with_hook(&mut lossy_rx, &overflow, || {
        match receives {
            // The channel is full when the producer publishes 2029. Once
            // the consumer frees capacity, the same producer sends 2047.
            0 => emit(2029),
            1 => emit(2047),
            _ => {}
        }
        receives += 1;
    });
    let first_batch_len = batch.len();
    process_lossy_push_envelope_batch(
        &tx,
        &metrics,
        &routes,
        &roots,
        &CompletedTaskIds::default(),
        batch,
        &mut statuses,
    );
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    let batch = drain_lossy_push_batch(&mut lossy_rx, &overflow);
    process_lossy_push_envelope_batch(
        &tx,
        &metrics,
        &routes,
        &roots,
        &CompletedTaskIds::default(),
        batch,
        &mut statuses,
    );
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    let mut delivered = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        let value: Value = serde_json::from_slice(frame.body()).unwrap();
        delivered.push(value["snapshot"]["seq"].as_u64().unwrap());
    }
    assert_eq!(
        delivered,
        vec![2047],
        "status publication must not regress across turns"
    );
    assert_eq!(
        first_batch_len, 3,
        "the channel and concurrent overflow belong to one batch"
    );
}

#[test]
fn status_push_rejects_delayed_producer_without_dropping_reliable_frames() {
    let (_dir, root) = test_root("status-delayed-producer");
    let (routes, roots) = progress_routes(&root, 1);
    let (tx, mut rx) = mpsc::channel(8);
    let metrics = DispatchPathMetrics::new();
    let mut statuses = StatusPushes::default();
    let mut completed = CompletedTaskIds::default();
    let (lossy_tx, mut lossy_rx) = mpsc::channel(8);
    let overflow = LossyOverflow::default();
    let sequence = AtomicU64::new(0);

    enqueue_lossy_push_frame_with_hook(
        &lossy_tx,
        &overflow,
        &sequence,
        root.clone(),
        status_frame(2029),
        || {
            // The older producer has an order but has not sent yet. Publish
            // the newer snapshot all the way into the writer before resuming.
            enqueue_lossy_push_frame(
                &lossy_tx,
                &overflow,
                &sequence,
                root.clone(),
                status_frame(2047),
            );
            let batch = drain_lossy_push_batch(&mut lossy_rx, &overflow);
            process_lossy_push_envelope_batch(
                &tx,
                &metrics,
                &routes,
                &roots,
                &completed,
                batch,
                &mut statuses,
            );
            statuses.drain_turn(&tx, &metrics, &routes, &roots);
            assert!(statuses.pending.is_empty());
        },
    );
    let reliable = |task: &str, completed: &mut CompletedTaskIds| {
        process_reliable_push_frame(
            &tx,
            &metrics,
            &routes,
            &roots,
            &SessionIdentities::default(),
            &mut HashMap::new(),
            &mut PushBuffer::default(),
            completed,
            root.clone(),
            completion_frame_with_session(task, "same-session"),
            None,
        );
    };
    reliable("completion-before", &mut completed);
    let batch = drain_lossy_push_batch(&mut lossy_rx, &overflow);
    process_lossy_push_envelope_batch(
        &tx,
        &metrics,
        &routes,
        &roots,
        &completed,
        batch,
        &mut statuses,
    );
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    reliable("completion-after", &mut completed);
    let delivered: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok())
        .map(|frame| serde_json::from_slice(frame.body()).unwrap())
        .collect();
    assert_eq!(
        delivered.len(),
        3,
        "only the stale status may be dropped: {delivered:?}"
    );
    assert_eq!(delivered[0]["snapshot"]["seq"], 2047);
    assert_eq!(delivered[1]["task_id"], "completion-before");
    assert_eq!(delivered[2]["task_id"], "completion-after");
}

#[test]
fn status_push_watermarks_follow_channels_and_preserve_pending_latest() {
    let (_dir, root) = test_root("status-watermark-lifetime");
    let (mut routes, mut roots) = progress_routes(&root, 2);
    let channel = route_key(1, 7);
    let other = route_key(2, 7);
    let (tx, mut rx) = mpsc::channel(1);
    let metrics = DispatchPathMetrics::new();
    let mut statuses = StatusPushes::default();
    let queue = |statuses: &mut StatusPushes, order, seq| {
        let PushFrame::StatusChanged(frame) = status_frame(seq) else {
            unreachable!()
        };
        statuses.queue(root.clone(), order, frame);
    };
    queue(&mut statuses, Some(2), 2047);
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    queue(&mut statuses, Some(1), 2029);
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    let first = rx.try_recv().unwrap();
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    let second = rx.try_recv().unwrap();
    assert_ne!(first.header.channel, second.header.channel);
    for frame in [first, second] {
        let value: Value = serde_json::from_slice(frame.body()).unwrap();
        assert_eq!(
            value["snapshot"]["seq"], 2047,
            "stale state replaced pending latest"
        );
    }
    assert_eq!(statuses.published.len(), 2);

    routes.remove(&channel);
    roots.get_mut(&root).unwrap().remove(&channel);
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    assert!(!statuses.published.contains_key(&channel));
    assert!(statuses.published.contains_key(&other));

    // Reusing a released channel starts a new publication history. A new
    // subscriber may receive an old envelope it has never observed before.
    routes.insert(channel, route_identity(&root, "same-session"));
    roots.get_mut(&root).unwrap().insert(channel);
    queue(&mut statuses, Some(1), 2029);
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    let frame = rx.try_recv().unwrap();
    assert_eq!(frame.header.channel, channel.channel);
    statuses.drain_turn(&tx, &metrics, &routes, &roots);
    assert!(
        rx.try_recv().is_err(),
        "the still-live channel must reject the stale envelope"
    );

    // An unsequenced update neither checks nor advances the channel's publication order.
    let published = statuses.published.clone();
    queue(&mut statuses, None, 0);
    for _ in 0..2 {
        statuses.drain_turn(&tx, &metrics, &routes, &roots);
        let frame = rx.try_recv().unwrap();
        let value: Value = serde_json::from_slice(frame.body()).unwrap();
        assert_eq!(value["snapshot"]["seq"], 0);
    }
    assert_eq!(statuses.published, published);
}
