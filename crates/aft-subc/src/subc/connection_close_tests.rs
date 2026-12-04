//! Loopback transport tests for bounded shutdown and terminal delivery.

use super::*;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpSocket};

/// A connected loopback pair: the daemon's accepted socket and the
/// module's socket split into the loop's reader and writer tasks.
struct Connection {
    daemon: TcpStream,
    reader_rx: mpsc::Receiver<Result<DecodedFrame, SubcError>>,
    reader_task: JoinHandle<()>,
    /// Set when the reader task drops the module's read half, which
    /// happens only once that task has stopped.
    reader_dropped: Arc<AtomicBool>,
    writer_tx: mpsc::Sender<WriterFrame>,
    writer_task: JoinHandle<Result<(), subc_transport::FrameIoError>>,
    metrics: Arc<DispatchPathMetrics>,
}

/// The module's read half, recording when it is dropped.
struct ObservedRead<R> {
    inner: R,
    dropped: Arc<AtomicBool>,
}

impl<R: AsyncRead + Unpin> AsyncRead for ObservedRead<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<R> Drop for ObservedRead<R> {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

async fn connect(daemon_recv_buffer: Option<u32>, module_send_buffer: Option<u32>) -> Connection {
    let listener_socket = TcpSocket::new_v4().unwrap();
    if let Some(size) = daemon_recv_buffer {
        // Accepted sockets inherit the listener's receive buffer.
        listener_socket.set_recv_buffer_size(size).unwrap();
    }
    listener_socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .unwrap();
    let listener: TcpListener = listener_socket.listen(1).unwrap();
    let address = listener.local_addr().unwrap();
    let module_socket = TcpSocket::new_v4().unwrap();
    if let Some(size) = module_send_buffer {
        module_socket.set_send_buffer_size(size).unwrap();
    }
    let (accepted, module) = tokio::join!(listener.accept(), module_socket.connect(address));
    let (daemon, _) = accepted.unwrap();
    let (read, write) = tokio::io::split(module.unwrap());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (reader_tx, reader_rx) = mpsc::channel(256);
    let reader_dropped = Arc::new(AtomicBool::new(false));
    let read = ObservedRead {
        inner: read,
        dropped: Arc::clone(&reader_dropped),
    };
    let reader_task = spawn_reader_task(read, reader_tx);
    let (writer_tx, writer_rx) = mpsc::channel(WRITER_QUEUE_CAPACITY);
    let (_, pong_rx) = mpsc::channel(WRITER_QUEUE_CAPACITY);
    let writer_task = spawn_writer_task(write, writer_rx, pong_rx, Arc::clone(&metrics));
    Connection {
        daemon,
        reader_rx,
        reader_task,
        reader_dropped,
        writer_tx,
        writer_task,
        metrics,
    }
}

async fn queue_response(connection: &Connection, body_len: usize) -> Vec<u8> {
    let frame = Frame::build(
        FrameType::Response,
        control_flags(),
        1,
        1,
        7,
        vec![b'r'; body_len],
    )
    .unwrap();
    let mut expected = frame.header.encode().to_vec();
    expected.extend_from_slice(&frame.body);
    wire::send_counted_channel(
        &connection.writer_tx,
        &connection.metrics.writer_queued,
        WriterFrame::plain(frame),
    )
    .await
    .unwrap_or_else(|_| panic!("writer queue closed"));
    expected
}

async fn send_pings(daemon: &mut TcpStream, count: u64) {
    for corr in 0..count {
        let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, corr, Vec::new()).unwrap();
        write_frame(daemon, &ping).await.unwrap();
    }
}

#[tokio::test]
async fn teardown_with_unread_daemon_input_still_delivers_every_written_byte() {
    // A small daemon receive buffer keeps most of the response in the
    // module's send queue when the socket is closed. A reset there drops
    // that queue on Linux and the daemon's unread bytes on Windows, so any
    // reset shows up as missing bytes or a reset error below.
    let mut connection = connect(Some(4 * 1024), Some(1024 * 1024)).await;
    // Input the loop never handles: more frames than the reader can
    // forward into its channel, followed by the daemon's half-close.
    send_pings(&mut connection.daemon, 1_000).await;
    connection.daemon.shutdown().await.unwrap();
    let expected = queue_response(&connection, 128 * 1024).await;
    let Connection {
        mut daemon,
        reader_rx,
        reader_task,
        writer_tx,
        writer_task,
        ..
    } = connection;
    drop(writer_tx);

    let close = close_daemon_connection(reader_rx, reader_task, writer_task).await;
    close.writer.expect("writer flushes and half-closes");
    assert!(close.input_ended, "the module consumes daemon input to EOF");

    // Read only after the module socket is gone, so whatever reaches the
    // daemon was delivered by the closed socket itself.
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), daemon.read_to_end(&mut received))
        .await
        .expect("daemon read finishes")
        .expect("module closed with FIN, not a reset");
    assert_eq!(received.len(), expected.len());
    assert!(
        received == expected,
        "daemon received the module's exact output"
    );
}

#[tokio::test]
async fn teardown_half_closes_so_a_daemon_waiting_for_eof_can_close_first() {
    let connection = connect(None, None).await;
    let expected = queue_response(&connection, 8 * 1024).await;
    let Connection {
        mut daemon,
        reader_rx,
        reader_task,
        writer_tx,
        writer_task,
        ..
    } = connection;
    // This daemon closes its side only after it has read the module's EOF,
    // and keeps its write side open until then.
    let daemon_task = tokio::spawn(async move {
        let mut received = Vec::new();
        daemon.read_to_end(&mut received).await.unwrap();
        send_pings(&mut daemon, 10).await;
        daemon.shutdown().await.unwrap();
        received
    });
    drop(writer_tx);

    let close = close_daemon_connection(reader_rx, reader_task, writer_task).await;
    close.writer.expect("writer flushes and half-closes");
    assert!(
        close.input_ended,
        "the daemon must see EOF and close its side before the module gives up waiting"
    );
    let received = tokio::time::timeout(Duration::from_secs(10), daemon_task)
        .await
        .expect("daemon finishes")
        .unwrap();
    assert!(
        received == expected,
        "daemon received the module's exact output"
    );
}

#[tokio::test]
async fn teardown_gives_up_on_a_daemon_that_never_closes_its_side() {
    let connection = connect(None, None).await;
    let expected = queue_response(&connection, 8 * 1024).await;
    let Connection {
        mut daemon,
        reader_rx,
        reader_task,
        reader_dropped,
        writer_tx,
        writer_task,
        ..
    } = connection;
    // This daemon reads the module's output to EOF, sends a little more,
    // and then keeps its write side open until the test releases it.
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let daemon_task = tokio::spawn(async move {
        let mut received = Vec::new();
        daemon.read_to_end(&mut received).await.unwrap();
        send_pings(&mut daemon, 10).await;
        let _ = release_rx.await;
        drop(daemon);
        received
    });
    drop(writer_tx);

    // The guard keeps a close that never gives up from hanging the test.
    let started = Instant::now();
    let close = tokio::time::timeout(
        Duration::from_secs(2),
        close_daemon_connection(reader_rx, reader_task, writer_task),
    )
    .await
    .expect("close_daemon_connection must stop waiting for a daemon that never closes");
    let elapsed = started.elapsed();
    let _ = release_tx.send(());

    close.writer.expect("writer flushes and half-closes");
    assert!(
        elapsed >= DAEMON_CLOSE_WAIT && elapsed < Duration::from_secs(2),
        "close waits out DAEMON_CLOSE_WAIT and no longer: {elapsed:?}"
    );
    assert!(
        !close.input_ended,
        "the daemon never closed its side, so input did not end"
    );
    assert!(
        reader_dropped.load(Ordering::SeqCst),
        "the reader task has stopped and released the read half"
    );
    let received = tokio::time::timeout(Duration::from_secs(10), daemon_task)
        .await
        .expect("daemon finishes")
        .unwrap();
    assert!(
        received == expected,
        "daemon received the module's exact output"
    );
}
