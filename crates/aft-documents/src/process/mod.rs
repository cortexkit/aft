//! One process-wide reader, separate from the tools' deadlines.

mod child;
mod platform;
mod transport;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use aft_store::ContentKey;

use crate::cache::{Cached, Key, Writes};
use crate::{DocumentError, DocumentText, Format, Limits};

pub(crate) use child::recover_pdf;
pub use child::{run_entry, ENTRY_ARG};
pub(crate) use wire::MAX_ANSWER_BYTES;

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const DOCUMENT_TIMEOUT: Duration = Duration::from_secs(20);
/// Bytes of documents that may wait for the reader. They belong to callers that
/// may be gone already, so without a limit a burst of large files would stay in
/// AFT's memory. It's room for two files of the largest size.
const MAX_QUEUED_BYTES: usize = 128 << 20;

/// AFT's one reader. A caller's deadline bounds its wait; the extraction may
/// finish later and publish a result for the next caller.
pub struct DocumentReader {
    worker: Mutex<Option<Worker>>,
    idle_timeout: Duration,
    document_timeout: Duration,
    queued_bytes: usize,
}

impl DocumentReader {
    pub fn global() -> &'static Self {
        static READER: OnceLock<DocumentReader> = OnceLock::new();
        READER.get_or_init(|| Self::new(IDLE_TIMEOUT, DOCUMENT_TIMEOUT))
    }

    fn new(idle_timeout: Duration, document_timeout: Duration) -> Self {
        Self {
            worker: Mutex::new(None),
            idle_timeout,
            document_timeout,
            queued_bytes: MAX_QUEUED_BYTES,
        }
    }

    /// Look up an already-read document without needing the original bytes.
    /// `root` is the originating configuration's resolved artifact cache root.
    pub fn known(
        &self,
        root: &Path,
        format: Format,
        content: &ContentKey,
    ) -> Option<Result<Arc<DocumentText>, DocumentError>> {
        Key::new(root, format, *content).get()
    }

    #[cfg(feature = "test-support")]
    pub fn keep_for_test(&self, root: &Path, content: ContentKey, text: DocumentText) {
        Key::new(root, text.format, content).put(&Ok(Arc::new(text)), &mut Default::default());
    }

    /// Read bytes already opened and hashed by the caller. `None` means that
    /// the document isn't read yet: it's still in the queue or in the reader, or
    /// the queue had no room for it until the deadline.
    pub fn read(
        &self,
        root: &Path,
        format: Format,
        content: ContentKey,
        bytes: Vec<u8>,
        deadline: Instant,
    ) -> Result<Option<Arc<DocumentText>>, DocumentError> {
        let limits = Limits::default();
        let request = wire::Request { format, limits };
        let key = Key::new(root, format, content);
        let worker = {
            let mut worker = self.worker.lock().unwrap();
            if worker.is_none() {
                *worker = Some(
                    Worker::start(self.idle_timeout, self.document_timeout)
                        .map_err(|_| ended("could not start document reader supervisor"))?,
                );
            }
            let worker = worker.as_ref().unwrap();
            (Arc::clone(&worker.pending), worker.tx.clone())
        };
        let flight = {
            let (pending, tx) = worker;
            let wait = deadline.saturating_duration_since(Instant::now());
            let (mut queue, _) = pending
                .room
                .wait_timeout_while(pending.queue.lock().unwrap(), wait, |queue| {
                    !queue.flights.contains_key(&key)
                        && !queue.has_room(bytes.len(), self.queued_bytes)
                })
                .unwrap();
            if let Some(flight) = queue.flights.get(&key) {
                Arc::clone(flight)
            } else if !queue.has_room(bytes.len(), self.queued_bytes) {
                return Ok(None);
            } else {
                let size = bytes.len();
                let flight = Arc::new(Flight::default());
                tx.send(Job {
                    key: key.clone(),
                    request,
                    bytes,
                    flight: Arc::clone(&flight),
                })
                .map_err(|_| ended("document reader supervisor ended"))?;
                queue.bytes += size;
                queue.flights.insert(key, Arc::clone(&flight));
                flight
            }
        };
        flight.wait_until(deadline)
    }
}

fn ended(what: &str) -> DocumentError {
    DocumentError::ReaderEnded { what: what.into() }
}

#[derive(Default)]
struct Flight {
    answer: Mutex<Option<Cached>>,
    complete: Condvar,
}

impl Flight {
    fn wait_until(&self, deadline: Instant) -> Result<Option<Arc<DocumentText>>, DocumentError> {
        let guard = self.answer.lock().unwrap();
        let (guard, _) = self
            .complete
            .wait_timeout_while(
                guard,
                deadline.saturating_duration_since(Instant::now()),
                |answer| answer.is_none(),
            )
            .unwrap();
        match guard.as_ref() {
            Some(answer) => answer.clone().map(Some),
            None => Ok(None),
        }
    }

    fn publish(&self, answer: Cached) {
        *self.answer.lock().unwrap() = Some(answer);
        self.complete.notify_all();
    }
}

struct Job {
    key: Key,
    request: wire::Request,
    bytes: Vec<u8>,
    flight: Arc<Flight>,
}

type Pending = Arc<Waiting>;

#[derive(Default)]
struct Waiting {
    queue: Mutex<Queue>,
    /// The reader took a document out of the queue.
    room: Condvar,
}

#[derive(Default)]
struct Queue {
    flights: HashMap<Key, Arc<Flight>>,
    /// Of the documents that the reader hasn't taken yet.
    bytes: usize,
}

impl Queue {
    /// One document always fits, however large it is.
    fn has_room(&self, bytes: usize, limit: usize) -> bool {
        self.bytes == 0 || self.bytes.saturating_add(bytes) <= limit
    }
}

struct Worker {
    pending: Pending,
    tx: mpsc::Sender<Job>,
}

impl Worker {
    fn start(idle_timeout: Duration, document_timeout: Duration) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let pending = Pending::default();
        let jobs = Arc::clone(&pending);
        thread::Builder::new()
            .name("document-supervisor".into())
            .spawn(move || {
                run_queue(rx, &jobs, idle_timeout, document_timeout);
            })?;
        Ok(Self { pending, tx })
    }
}

fn run_queue(rx: mpsc::Receiver<Job>, pending: &Pending, idle: Duration, timeout: Duration) {
    let mut child = None;
    let mut writes = Writes::default();
    loop {
        let job = match rx.recv_timeout(idle) {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                child = None;
                match rx.recv() {
                    Ok(job) => job,
                    Err(_) => break,
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Job {
            key,
            request,
            bytes,
            flight,
        } = job;
        pending.queue.lock().unwrap().bytes -= bytes.len();
        pending.room.notify_all();
        let answer = key.get().unwrap_or_else(|| {
            read_and_keep(&key, request, bytes, &mut child, timeout, &mut writes)
        });
        flight.publish(answer);
        pending.queue.lock().unwrap().flights.remove(&key);
        // A caller without room may have waited for this very document.
        pending.room.notify_all();
    }
}

fn read_and_keep(
    key: &Key,
    request: wire::Request,
    bytes: Vec<u8>,
    child: &mut Option<transport::Reader>,
    timeout: Duration,
    writes: &mut Writes,
) -> Cached {
    let file_limit = request.limits.file_bytes;
    let answer = if bytes.len() as u64 > file_limit {
        Err(DocumentError::FileTooLarge { limit: file_limit })
    } else {
        let deadline = Instant::now() + timeout;
        if child.as_mut().is_some_and(transport::Reader::ended) {
            *child = None;
        }
        if child.is_none() {
            // A setup failure says nothing about these bytes. Unlike a reader
            // lost during extraction, it must not poison the document cache.
            *child = Some(
                transport::Reader::start(deadline)
                    .map_err(|_| ended("could not launch document reader"))?,
            );
        }
        let result = child.as_mut().unwrap().read(request, bytes, deadline);
        if matches!(result, Err(DocumentError::ReaderEnded { .. })) {
            *child = None;
        }
        result
    };
    key.put(&answer, writes);
    answer
}
