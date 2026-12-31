use crate::subc::test_support::test_root;
use aft_base::protocol::{ProgressFrame, ProgressKind, ProgressOrigin, PushFrame};
use aft_subc::testing::health_status::{push::*, DispatchPathMetrics};
use serde_json::Value;
use std::{collections::HashMap, sync::atomic::AtomicU64};
use subc_protocol::FrameType;
use tokio::sync::mpsc;

fn progress(chunk: &str) -> PushFrame {
    let mut frame = ProgressFrame::new("req-41", ProgressKind::Stdout, chunk);
    frame.origin = Some(ProgressOrigin {
        channel: 1,
        epoch: 7,
        corr: 41,
    });
    PushFrame::Progress(frame)
}

#[test]
fn progress_pressure_bounds_serialized_frames_and_counts_writer_saturation() {
    let (_dir, root) = test_root("progress-writer-pressure");
    let (routes, roots) = progress_routes(&root, 50);
    let (tx, mut rx) = mpsc::channel(4);
    let metrics = DispatchPathMetrics::new();
    let chunk = "\u{0000}".repeat(15_000);

    let result = fan_out_lossy_push_frame(&tx, &metrics, &routes, &roots, &root, &progress(&chunk));
    assert_eq!(result.sent_frames, 4, "fill the writer without blocking");
    assert!(
        metrics.snapshot(&HashMap::new())["writer"]["saturation_count"]
            .as_u64()
            .expect("writer saturation metric")
            > 0
    );

    let mut got = String::new();
    for _ in 0..4 {
        let frame = rx.try_recv().expect("bounded progress frame");
        let h = frame.header;
        assert_eq!(
            (h.ty, h.channel, h.epoch, h.corr),
            (FrameType::Push, 1, 7, 41)
        );
        assert!(frame.body().len() <= 16 * 1024, "bound JSON-escaped bytes");
        let body: Value = serde_json::from_slice(frame.body()).unwrap();
        got.push_str(body["chunk"].as_str().expect("progress output"));
    }
    assert!(!got.is_empty() && got.len() < chunk.len() && chunk.starts_with(&got));
    assert!(rx.try_recv().is_err());
}

#[test]
fn progress_pressure_merges_overflow_created_during_channel_drain() {
    let (_dir, root) = test_root("progress-overflow-race");
    let (routes, roots) = progress_routes(&root, 2);
    let (tx, mut rx) = mpsc::channel(4);
    let metrics = DispatchPathMetrics::new();
    let (lossy_tx, mut lossy_rx) = mpsc::channel(1);
    let overflow = LossyOverflow::default();
    let sequence = AtomicU64::new(0);
    let emit = |chunk| {
        enqueue_lossy_push_frame(
            &lossy_tx,
            &overflow,
            &sequence,
            root.clone(),
            progress(chunk),
        );
    };

    emit("queued");
    let mut received = 0;
    let batch = drain_lossy_push_batch_with_hook(&mut lossy_rx, &overflow, || {
        match received {
            0 => emit("overflow while full"),
            1 => emit("latest after capacity opens"),
            _ => {}
        }
        received += 1;
    });
    assert_eq!(
        batch.len(),
        3,
        "concurrent overflow must join the same batch"
    );
    for batch in [batch, drain_lossy_push_batch(&mut lossy_rx, &overflow)] {
        process_lossy_push_envelope_batch(
            &tx,
            &metrics,
            &routes,
            &roots,
            &CompletedTaskIds::default(),
            batch,
        );
    }

    let frame = rx.try_recv().expect("coalesced progress");
    assert_eq!((frame.header.channel, frame.header.corr), (1, 41));
    let body: Value = serde_json::from_slice(frame.body()).unwrap();
    assert_eq!(body["chunk"], "latest after capacity opens");
    assert!(
        rx.try_recv().is_err(),
        "older progress must not leak into a later batch"
    );
}
