//! Outbound queue servicing and frame writes to the daemon socket.

use super::*;

/// Bounded guard for control-frame sends. If the daemon stops reading and the
/// writer queue stays full, tear the subc edge down instead of stalling the
/// route loop indefinitely.
pub(super) const CONTROL_SEND_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) const WRITER_QUEUE_CAPACITY: usize = 256;

pub(super) fn spawn_writer_task<W>(
    mut write: W,
    mut rx: mpsc::Receiver<WriterFrame>,
    mut pong_rx: mpsc::Receiver<WriterFrame>,
    metrics: Arc<DispatchPathMetrics>,
) -> JoinHandle<Result<(), subc_transport::FrameIoError>>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut write_buffer = Vec::new();
        let mut bulk_open = true;
        let mut pong_open = true;
        let mut prefer_pong = true;
        loop {
            // Pongs may precede queued tool replies, but never interrupt a frame
            // already being written. Alternate ready lanes so sustained Pings
            // cannot starve tool replies.
            let (queued, control) = if prefer_pong {
                tokio::select! {
                    biased;
                    item = pong_rx.recv(), if pong_open => { pong_open = item.is_some(); (item, true) }
                    item = rx.recv(), if bulk_open => { bulk_open = item.is_some(); (item, false) }
                    else => break,
                }
            } else {
                tokio::select! {
                    biased;
                    item = rx.recv(), if bulk_open => { bulk_open = item.is_some(); (item, false) }
                    item = pong_rx.recv(), if pong_open => { pong_open = item.is_some(); (item, true) }
                    else => break,
                }
            };
            let Some(mut queued) = queued else {
                continue;
            };
            prefer_pong = !control;
            decrement_counted_channel(&metrics.writer_queued);
            if !queued.begin_ack_write() {
                continue;
            }
            queued
                .prepare_service_delivery(!metrics.test_legacy_route_edge.load(Ordering::Relaxed))
                .map_err(|error| {
                    metrics.close_shell_reply_connection(true);
                    subc_transport::FrameIoError::Io(io::Error::other(error.to_string()))
                })?;
            let measure = queued.tool_response_trace.is_some();
            let dequeued = measure.then(Instant::now);
            let dequeued_cpu = measure.then(crate::clock::ThreadCpuSample::now).flatten();
            metrics.writer_active.store(true, Ordering::Relaxed);
            let write_timing = write_frame_contiguous(
                &mut write,
                queued.frame(),
                queued.body(),
                &mut write_buffer,
                measure,
            )
            .await;
            metrics.writer_active.store(false, Ordering::Relaxed);
            let write_timing = match write_timing {
                Ok(write_timing) => write_timing,
                Err(error) => {
                    queued.finish_ack_write(false);
                    metrics.close_shell_reply_connection(true);
                    if let Some(trace) = queued.tool_response_trace.as_ref() {
                        trace.note_write_failure(&error.to_string());
                    }
                    return Err(error);
                }
            };
            queued.finish_ack_write(true);
            metrics.tool_replied(queued.frame(), queued.held_reply);

            if let (Some(trace), Some(dequeued), Some(write_timing)) =
                (queued.tool_response_trace.take(), dequeued, write_timing)
            {
                if let Some(completed) = trace.finish(
                    dequeued,
                    write_timing.write_started,
                    write_timing.write_finished,
                    write_timing.frame_bytes,
                    crate::clock::ThreadCpuSample::elapsed(
                        dequeued_cpu,
                        write_timing.write_started_cpu,
                    ),
                ) {
                    let session = completed.session.id().to_owned();
                    log_ctx::with_context(Some(completed.session), || {
                        crate::logging::note_tool_call_trace(
                            &completed.name,
                            &session,
                            &completed.root,
                            (completed.channel, queued.header.epoch),
                            completed.corr,
                            completed.phases,
                            completed.caller,
                        );
                    });
                }
            }
        }
        // Every queued frame is in the kernel. Half-close now, while the read
        // half is still open, so the daemon reads EOF right after the last
        // frame and can end its own side; teardown waits for that before it
        // drops the socket (see `close_daemon_connection`).
        write
            .shutdown()
            .await
            .map_err(subc_transport::FrameIoError::Io)?;
        Ok(())
    })
}

pub(super) struct FrameWriteTiming {
    write_started: Instant,
    write_started_cpu: Option<crate::clock::ThreadCpuSample>,
    write_finished: Instant,
    pub(super) frame_bytes: usize,
}

/// Encode one complete frame into the existing reusable buffer and write it
/// without interleaving bytes from another channel. Timing is collected only
/// for tool responses, so Push and control frames add no clock reads.
pub(super) async fn write_frame_contiguous<W>(
    writer: &mut W,
    frame: &Frame,
    body: &[u8],
    buffer: &mut Vec<u8>,
    measure: bool,
) -> Result<Option<FrameWriteTiming>, subc_transport::FrameIoError>
where
    W: AsyncWrite + Unpin,
{
    if frame.header.len as usize != body.len() {
        return Err(subc_transport::FrameIoError::BodyLengthMismatch {
            header_len: frame.header.len,
            body_len: body.len(),
        });
    }

    let header = frame.header.encode();
    buffer.clear();
    buffer.reserve(header.len() + body.len());
    buffer.extend_from_slice(&header);
    buffer.extend_from_slice(body);
    let write_started = measure.then(Instant::now);
    let write_started_cpu = measure.then(crate::clock::ThreadCpuSample::now).flatten();
    writer
        .write_all(buffer)
        .await
        .map_err(subc_transport::FrameIoError::Io)?;
    let frame_bytes = buffer.len();
    let write_finished = measure.then(Instant::now);
    // A single large response must not pin its scratch allocation until disconnect.
    if buffer.capacity() > 64 * 1024 {
        *buffer = Vec::new();
    }
    Ok(write_started.map(|write_started| FrameWriteTiming {
        write_started,
        write_started_cpu,
        write_finished: write_finished.expect("measured write has a finish timestamp"),
        frame_bytes,
    }))
}

pub(super) async fn finish_writer_task(
    mut writer_task: JoinHandle<Result<(), subc_transport::FrameIoError>>,
) -> Result<(), SubcError> {
    match tokio::time::timeout(exit_tail_remaining(), &mut writer_task).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(SubcError::FrameIo(error)),
        Ok(Err(error)) => Err(SubcError::WriterJoin(error)),
        Err(_) => {
            writer_task.abort();
            let _ = writer_task.await;
            Err(SubcError::FrameIo(subc_transport::FrameIoError::Io(
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "subc writer did not finish within the exit tail budget",
                ),
            )))
        }
    }
}
