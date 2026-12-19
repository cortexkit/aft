//! Stdio writes belong to the server's writer thread, never an executor job.
//! A suspended server can fill its stdin pipe indefinitely. Timing out the
//! acknowledgement leaves the process alive and the frame intact, so resuming
//! the server can finish that frame without corrupting JSON-RPC framing.

use std::io::{self, BufWriter};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(all(test, unix))]
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crossbeam_channel::{
    bounded, select_biased, Receiver, RecvTimeoutError, SendTimeoutError, Sender,
};

use super::{initialize_cancellation::InitializeCancellation, transport, LspError};

// Running-server callers may hold the manager lock on an executor thread.
// Do not make them wait for a wedged server to drain its pipe.
pub(crate) const STDIN_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(super) struct InitializeWrite {
    pub(super) deadline: Instant,
    pub(super) cancellation: Option<Arc<InitializeCancellation>>,
}

impl InitializeWrite {
    fn cancelled(&self) -> Option<Instant> {
        self.cancellation
            .as_deref()
            .and_then(InitializeCancellation::deadline)
    }

    fn check_dispatch(&self) -> Result<(), LspError> {
        if self.cancelled().is_some() {
            Err(LspError::ProjectClosed)
        } else if Instant::now() >= self.deadline {
            Err(initialize_write_timeout())
        } else {
            Ok(())
        }
    }

    fn poll_until(&self, until: Instant) -> Instant {
        // Process exit can shorten the cancellation grace while the writer
        // is blocked. Recheck that cutoff without interrupting the frame.
        if self.cancellation.is_some() {
            until.min(Instant::now() + Duration::from_millis(50))
        } else {
            until
        }
    }

    fn wait_for_ack(
        &self,
        rx: &Receiver<Result<u64, LspError>>,
    ) -> Result<Result<u64, LspError>, RecvTimeoutError> {
        loop {
            let until = self
                .cancelled()
                .map_or(self.deadline, |cancelled| cancelled.min(self.deadline));
            let result = rx.recv_deadline(self.poll_until(until));
            if matches!(result, Err(RecvTimeoutError::Timeout)) && Instant::now() < until {
                continue;
            }
            // A successful write means initialize may already be in flight.
            // Let the client wait for the reply up to the cancellation cutoff.
            if !matches!(result, Ok(Ok(_))) && self.cancelled().is_some() {
                return Ok(Err(LspError::ProjectClosed));
            }
            return result;
        }
    }
}

fn initialize_write_timeout() -> LspError {
    LspError::Timeout("stdin write exceeded the initialize deadline".into())
}

struct WriteJob {
    payload: String,
    done: Sender<Result<u64, LspError>>,
    startup: Option<InitializeWrite>,
}

#[derive(Clone)]
pub(crate) struct LspWriter {
    tx: Sender<WriteJob>,
    close: Sender<()>,
    received: Arc<AtomicU64>,
    order: Arc<AtomicU64>,
    silent_at: Arc<AtomicU64>,
    #[cfg(all(test, unix))]
    write_lock: Arc<Mutex<()>>,
}

impl LspWriter {
    pub(crate) fn spawn(stdin: ChildStdin) -> io::Result<Self> {
        let (tx, rx) = bounded::<WriteJob>(1);
        let (close, close_rx) = bounded(1);
        #[cfg(all(test, unix))]
        let write_lock = Arc::new(Mutex::new(()));
        #[cfg(all(test, unix))]
        let worker_lock = Arc::clone(&write_lock);
        let order = Arc::new(AtomicU64::new(0));
        let worker_order = Arc::clone(&order);
        std::thread::Builder::new()
            .name("aft-lsp-stdin".into())
            .spawn(move || {
                let mut writer = BufWriter::new(stdin);
                loop {
                    let job = select_biased! {
                        recv(close_rx) -> _ => break,
                        recv(rx) -> job => match job {
                            Ok(job) => job,
                            Err(_) => break,
                        },
                    };
                    let result = (|| {
                        #[cfg(all(test, unix))]
                        let _guard = worker_lock
                            .lock()
                            .map_err(|_| LspError::Io(io::Error::other("writer lock poisoned")))?;
                        // A queued handshake frame must not start after its
                        // deadline or after the project closed.
                        if let Some(startup) = &job.startup {
                            startup.check_dispatch()?;
                        }
                        // Order actual FIFO dispatch, not time spent waiting
                        // in the writer queue. Only successful sends expose
                        // this fence to the synchronized document store.
                        let sent_order = worker_order.fetch_add(1, Ordering::SeqCst) + 1;
                        transport::write_message(&mut writer, &job.payload)?;
                        Ok(sent_order)
                    })();
                    let _ = job.done.try_send(result);
                }
            })?;
        Ok(Self {
            tx,
            close,
            received: Arc::new(AtomicU64::new(1)),
            order,
            silent_at: Arc::new(AtomicU64::new(0)),
            #[cfg(all(test, unix))]
            write_lock,
        })
    }

    /// Ask the worker to drop stdin even if reader or request clones still exist.
    /// Do not wait: the worker may be stuck writing to a non-reading child.
    pub(super) fn close_stdin(&self) {
        let _ = self.close.try_send(());
    }

    pub(crate) fn received_count(&self) -> u64 {
        self.received.load(Ordering::Acquire)
    }

    pub(crate) fn note_received(&self) -> u64 {
        self.received.fetch_add(1, Ordering::AcqRel);
        self.order.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(super) fn observed_order(&self) -> u64 {
        self.order.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_unresponsive_if_silent(&self, observed: u64) {
        // Compare epochs rather than clearing a flag: a reply racing this
        // store still makes the server responsive, even if it arrived first.
        if self.received_count() == observed {
            self.silent_at.store(observed, Ordering::Release);
        }
    }

    pub(crate) fn is_unresponsive(&self) -> bool {
        self.silent_at.load(Ordering::Acquire) == self.received_count()
    }

    pub(crate) fn send(&self, payload: String) -> Result<(), LspError> {
        self.send_ordered(payload).map(|_| ())
    }

    pub(crate) fn send_ordered(&self, payload: String) -> Result<u64, LspError> {
        self.send_with_budget(payload, None)
    }

    pub(super) fn send_with_budget(
        &self,
        payload: String,
        startup: Option<InitializeWrite>,
    ) -> Result<u64, LspError> {
        if self.is_unresponsive() {
            return Err(LspError::ServerNotReady("server not responding".into()));
        }
        let observed = self.received_count();
        let deadline = startup.as_ref().map_or_else(
            || Instant::now() + STDIN_WRITE_TIMEOUT,
            |startup| startup.deadline,
        );
        let (done, rx) = bounded(1);
        let mut job = WriteJob {
            payload,
            done,
            startup: startup.clone(),
        };
        loop {
            if let Some(startup) = &startup {
                startup.check_dispatch()?;
            }
            let until = startup
                .as_ref()
                .map_or(deadline, |startup| startup.poll_until(deadline));
            match self.tx.send_deadline(job, until) {
                Ok(()) => break,
                Err(SendTimeoutError::Timeout(queued)) if startup.is_some() => job = queued,
                Err(_) => {
                    self.mark_unresponsive_if_silent(observed);
                    return Err(LspError::ServerNotReady(
                        "server not responding: stdin writer unavailable".into(),
                    ));
                }
            }
        }
        let result = match &startup {
            Some(startup) => startup.wait_for_ack(&rx),
            None => rx.recv_deadline(deadline),
        };
        match result {
            Ok(result) => result,
            Err(RecvTimeoutError::Disconnected) if startup.is_some() => Err(
                LspError::ServerNotReady("stdin writer disconnected during initialize".into()),
            ),
            Err(_) => {
                self.mark_unresponsive_if_silent(observed);
                Err(if startup.is_some() {
                    initialize_write_timeout()
                } else {
                    LspError::Timeout("server not responding: stdin write exceeded 250ms".into())
                })
            }
        }
    }

    /// Reader responses and cancellation are best-effort, without a wait that
    /// could strand the reader or extend an already-expired request deadline.
    pub(crate) fn send_best_effort(&self, payload: String) {
        let (done, _) = bounded(1);
        if self
            .tx
            .try_send(WriteJob {
                payload,
                done,
                startup: None,
            })
            .is_err()
        {
            self.mark_unresponsive_if_silent(self.received_count());
        }
    }

    /// Wait briefly for space in the writer queue, not for the wire write.
    /// A burst of server requests can occupy the slot even when stdin is healthy.
    pub(crate) fn enqueue_bounded(&self, payload: String) -> bool {
        let (done, _) = bounded(1);
        if self
            .tx
            .send_timeout(
                WriteJob {
                    payload,
                    done,
                    startup: None,
                },
                STDIN_WRITE_TIMEOUT,
            )
            .is_err()
        {
            self.mark_unresponsive_if_silent(self.received_count());
            false
        } else {
            true
        }
    }

    /// Queue a frame only if the writer's one slot is free, without waiting.
    /// A taken slot is not evidence of a silent server, so this never marks
    /// it unresponsive. Returns the payload when the slot is taken or the
    /// writer thread has stopped.
    pub(crate) fn try_enqueue(&self, payload: String) -> Result<(), String> {
        let (done, _) = bounded(1);
        self.tx
            .try_send(WriteJob {
                payload,
                done,
                startup: None,
            })
            .map_err(|error| error.into_inner().payload)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn poison_for_test(&self) {
        let write_lock = Arc::clone(&self.write_lock);
        let _ = std::thread::spawn(move || {
            let _guard = write_lock.lock().expect("writer lock");
            panic!("poison lsp writer for test");
        })
        .join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_initialize_preserves_the_ack_for_a_dispatched_write() {
        let cancellation = Arc::new(InitializeCancellation::default());
        let initialize = InitializeWrite {
            deadline: Instant::now() + Duration::from_secs(30),
            cancellation: Some(Arc::clone(&cancellation)),
        };
        let (done, ack) = bounded(1);

        initialize.check_dispatch().unwrap();
        // The server can receive the frame and the project can close before
        // the startup worker observes the write acknowledgement.
        cancellation.cancel(None);
        done.send(Ok(7)).unwrap();

        assert_eq!(initialize.wait_for_ack(&ack).unwrap().unwrap(), 7);
        assert!(matches!(
            initialize.check_dispatch(),
            Err(LspError::ProjectClosed)
        ));
    }
}
