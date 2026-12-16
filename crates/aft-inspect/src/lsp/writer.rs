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

use crossbeam_channel::{bounded, select_biased, Sender};

use super::{initialize_cancellation::InitializeCancellation, transport, LspError};

pub(crate) const STDIN_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

struct WriteJob {
    payload: String,
    done: Sender<Result<u64, LspError>>,
    startup: Option<Arc<InitializeCancellation>>,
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
                        // Check at dispatch, not at enqueue: a frame waiting in
                        // the writer queue must not start after cancellation.
                        if job.startup.as_ref().is_some_and(|s| s.deadline().is_some()) {
                            return Err(LspError::ProjectClosed);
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
        self.send_startup(payload, None)
    }

    pub(super) fn send_startup(
        &self,
        payload: String,
        startup: Option<Arc<InitializeCancellation>>,
    ) -> Result<u64, LspError> {
        if self.is_unresponsive() {
            return Err(LspError::ServerNotReady("server not responding".into()));
        }
        let observed = self.received_count();
        let deadline = Instant::now() + STDIN_WRITE_TIMEOUT;
        let (done, rx) = bounded(1);
        if self
            .tx
            .send_deadline(
                WriteJob {
                    payload,
                    done,
                    startup,
                },
                deadline,
            )
            .is_err()
        {
            self.mark_unresponsive_if_silent(observed);
            return Err(LspError::ServerNotReady(
                "server not responding: stdin writer unavailable".into(),
            ));
        }
        match rx.recv_deadline(deadline) {
            Ok(result) => result,
            Err(_) => {
                self.mark_unresponsive_if_silent(observed);
                Err(LspError::Timeout(
                    "server not responding: stdin write exceeded 250ms".into(),
                ))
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
