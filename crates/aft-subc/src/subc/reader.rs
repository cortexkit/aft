use super::{DecodedFrame, PhaseTrace, SubcError};
#[cfg(any(test, feature = "test-timing-hooks"))]
use std::time::Duration;
use std::time::Instant;
#[cfg(any(test, feature = "test-timing-hooks"))]
use subc_protocol::FrameType;
use subc_transport::read_frame;
use tokio::{io::AsyncRead, sync::mpsc, task::JoinHandle};

pub(super) fn spawn_reader_task<R>(
    mut read: R,
    tx: mpsc::Sender<Result<DecodedFrame, SubcError>>,
) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut arrival_order = 0;
        loop {
            match read_frame(&mut read).await {
                Ok(Some(frame)) => {
                    arrival_order += 1;
                    let phase_trace =
                        PhaseTrace::new(Instant::now()).with_arrival_order(arrival_order);
                    #[cfg(any(test, feature = "test-timing-hooks"))]
                    let delay_after_ping =
                        frame.header.ty == FrameType::Ping && frame.header.corr == 124;
                    let decoded = DecodedFrame {
                        parsed_body: Default::default(),
                        confinement: None,
                        launch_restore: None,
                        codemode_policies: None,
                        frame,
                        phase_trace,
                    };
                    if tx.send(Ok(decoded)).await.is_err() {
                        // The loop is done with the connection. Keep consuming
                        // input until the daemon closes its side, so the
                        // socket is not closed over unread bytes (teardown
                        // bounds this wait; see `close_daemon_connection`).
                        discard_input_until_eof(&mut read).await;
                        return;
                    }
                    #[cfg(any(test, feature = "test-timing-hooks"))]
                    if delay_after_ping {
                        let delay = std::env::var("AFT_TEST_TIMING_DELAY_MS")
                            .ok()
                            .and_then(|value| value.parse().ok())
                            .unwrap_or(0);
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
                Ok(None) => {
                    // EOF: let the loop observe channel close as "daemon closed".
                    return;
                }
                Err(error) => {
                    // A killed daemon surfaces as ConnectionReset (RST) on
                    // Windows where Unix delivers a clean EOF (FIN); a
                    // mid-teardown daemon can also abort the socket. Both mean
                    // "daemon went away", not a wire fault — normalize them to
                    // the clean-close path so module exit behavior matches
                    // across platforms.
                    if let subc_transport::FrameIoError::Io(io_error) = &error {
                        if matches!(
                            io_error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) {
                            log::info!(
                                "subc attach: connection reset by daemon; treating as close"
                            );
                            return;
                        }
                    }
                    let _ = tx.send(Err(SubcError::FrameIo(error))).await;
                    return;
                }
            }
        }
    })
}

/// Reads and drops connection input until EOF or a read error.
async fn discard_input_until_eof<R>(read: &mut R)
where
    R: AsyncRead + Unpin,
{
    let mut scratch = vec![0u8; 16 * 1024];
    loop {
        match tokio::io::AsyncReadExt::read(read, &mut scratch).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}
