//! Tests for writer fairness and priority during bulk egress.

use super::*;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll, Waker};

#[derive(Default)]
pub(super) struct Gate {
    pub(super) blocked: AtomicBool,
    waiter: StdMutex<Option<Waker>>,
    pub(super) entered: Notify,
}
impl Gate {
    pub(super) fn release(&self) {
        self.blocked.store(false, Ordering::SeqCst);
        if let Some(waiter) = self.waiter.lock().unwrap().take() {
            waiter.wake();
        }
    }
}
pub(super) struct ReleaseOnDrop(pub(super) Arc<Gate>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}
pub(super) struct GatedWriter<W> {
    pub(super) inner: W,
    pub(super) gate: Arc<Gate>,
}
impl<W: AsyncWrite + Unpin> AsyncWrite for GatedWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.gate.blocked.load(Ordering::SeqCst) {
            *self.gate.waiter.lock().unwrap() = Some(cx.waker().clone());
            self.gate.entered.notify_one();
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn pong_and_bulk_writer_lanes_alternate_and_both_drain_after_close() {
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (bulk_tx, bulk_rx) = mpsc::channel(8);
    let (pong_tx, pong_rx) = mpsc::channel(8);
    for index in 0..4 {
        send_reliable_writer_frame(
            &bulk_tx,
            &metrics,
            Frame::build(
                FrameType::Response,
                control_flags(),
                0,
                0,
                100 + index,
                Vec::new(),
            )
            .unwrap(),
            "bulk fairness",
        )
        .await
        .unwrap();
        send_reliable_writer_frame(
            &pong_tx,
            &metrics,
            Frame::build(
                FrameType::Pong,
                control_flags(),
                0,
                0,
                200 + index,
                Vec::new(),
            )
            .unwrap(),
            "control fairness",
        )
        .await
        .unwrap();
    }
    drop(bulk_tx);
    drop(pong_tx);
    let (writer, mut reader) = tokio::io::duplex(1024);
    let task = spawn_writer_task(writer, bulk_rx, pong_rx, metrics.clone());
    for index in 0..4 {
        assert_eq!(
            read_frame(&mut reader).await.unwrap().unwrap().header.corr,
            200 + index
        );
        assert_eq!(
            read_frame(&mut reader).await.unwrap().unwrap().header.corr,
            100 + index
        );
    }
    task.await.unwrap().unwrap();
    assert_eq!(metrics.writer_queued.load(Ordering::Relaxed), 0);
    for close_bulk_first in [false, true] {
        let (bulk_tx, bulk_rx) = mpsc::channel(1);
        let (pong_tx, pong_rx) = mpsc::channel(1);
        let sender = if close_bulk_first { &pong_tx } else { &bulk_tx };
        let ty = if close_bulk_first {
            FrameType::Pong
        } else {
            FrameType::Response
        };
        send_reliable_writer_frame(
            sender,
            &metrics,
            Frame::build(ty, control_flags(), 0, 0, 300, Vec::new()).unwrap(),
            "one surviving lane",
        )
        .await
        .unwrap();
        drop(bulk_tx);
        drop(pong_tx);
        let (writer, mut reader) = tokio::io::duplex(1024);
        let task = spawn_writer_task(writer, bulk_rx, pong_rx, metrics.clone());
        assert_eq!(
            read_frame(&mut reader).await.unwrap().unwrap().header.corr,
            300
        );
        task.await.unwrap().unwrap();
    }
    assert_eq!(metrics.writer_queued.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn pong_overtakes_saturated_bulk_without_losing_any_terminal() {
    let _storage = crate::test_env::without_storage_override();
    let storage = tempfile::tempdir().unwrap();
    let storage_path = storage.path().to_path_buf();
    let executor = Arc::new(Executor::new());
    let module_executor = executor.clone();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let gate = Arc::new(Gate::default());
    let _release = ReleaseOnDrop(gate.clone());
    let (setup_tx, mut setup_rx) = mpsc::unbounded_channel();
    let hooks = stall_watchdog::FrameLoopTestHooks {
        before_turn_work: None,
        metrics: metrics.clone(),
        config: None,
        before_speech_open: None,
        before_frame: Arc::new(|| {}),
        writer_setup: Some(Arc::new(move |writer| {
            setup_tx.send(writer).unwrap();
        })),
    };
    let (mut daemon, module_stream) = tokio::io::duplex(1024 * 1024);
    let module_gate = gate.clone();
    let module = crate::subc::task_scope_runtime::spawn_module_loop(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read, write) = tokio::io::split(module_stream);
        runtime.block_on(run_module_loop(
            read,
            GatedWriter {
                inner: write,
                gate: module_gate,
            },
            &storage_path.join("connection.json"),
            crate::test_app(),
            module_executor,
            |request, ctx| {
                if request.command == "configure" {
                    crate::commands::configure::handle_configure(&request, ctx)
                } else {
                    Response::success(request.id, json!({}))
                }
            },
            Some(test_support::bind_config_without_indexes(&storage_path)),
            false,
            usize::MAX,
            None,
            &storage_path,
            QuiescedLsp::ReapInBackground,
            None,
            None,
            Some(hooks),
        ))
    });
    let hello = read_frame(&mut daemon).await.unwrap().unwrap();
    assert_eq!(hello.header.ty, FrameType::Hello);
    gate.blocked.store(true, Ordering::SeqCst);
    write_frame(
        &mut daemon,
        &Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            HELLO_CORR,
            b"{}".to_vec(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let writer = setup_rx.recv().await.unwrap();
    let count = 2 * WRITER_QUEUE_CAPACITY + 2;
    for index in 0..count {
        let frame = Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            1000 + index as u64,
            serde_json::to_vec(&json!({"bulk":index})).unwrap(),
        )
        .unwrap();
        send_reliable_writer_frame(&writer, &metrics, frame, "bulk fixture")
            .await
            .unwrap();
        if index == 0 {
            gate.entered.notified().await;
        }
    }
    assert_eq!(writer.capacity(), 0);
    let queued = metrics.writer_queued.load(Ordering::Relaxed);
    write_frame(
        &mut daemon,
        &Frame::build(FrameType::Ping, control_flags(), 0, 0, 42, Vec::new()).unwrap(),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while metrics.writer_queued.load(Ordering::Relaxed) == queued {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("Pong must be admitted while the bulk queues stay full");
    gate.release();
    let first = read_frame(&mut daemon).await.unwrap().unwrap();
    assert_eq!(first.header.corr, 1000);
    let pong = read_frame(&mut daemon).await.unwrap().unwrap();
    assert_eq!(pong.header.ty, FrameType::Pong);
    assert_eq!(pong.header.corr, 42);
    for index in 1..count {
        let frame = read_frame(&mut daemon).await.unwrap().unwrap();
        assert_eq!(frame.header.corr, 1000 + index as u64);
    }
    drop(writer);
    write_frame(
        &mut daemon,
        &Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 99, Vec::new()).unwrap(),
    )
    .await
    .unwrap();
    assert!(module.join().unwrap().is_ok());
    assert_eq!(metrics.writer_queued.load(Ordering::Relaxed), 0);
    assert!(!metrics.writer_active.load(Ordering::Relaxed));
}
