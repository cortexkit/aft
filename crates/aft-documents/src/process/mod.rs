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
use crate::{
    DocumentError, DocumentText, EditRefusal, EditRequest, EditedDocument, Format, Limits,
};

pub(crate) use child::recover_pdf;
pub use child::{run_entry, ENTRY_ARG};
pub(crate) use wire::MAX_ANSWER_BYTES;

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const DOCUMENT_TIMEOUT: Duration = Duration::from_secs(20);

/// AFT's one reader. A caller's deadline bounds its wait; the extraction may
/// finish later and publish a result for the next caller.
pub struct DocumentReader {
    worker: Mutex<Option<Worker>>,
    idle_timeout: Duration,
    document_timeout: Duration,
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

    /// Keep a verified reading under the key of the file that produced it.
    pub fn keep(&self, root: &Path, content: ContentKey, text: DocumentText) {
        Key::new(root, text.format, content).put(&Ok(Arc::new(text)), &mut Default::default());
    }

    #[cfg(feature = "test-support")]
    pub fn keep_for_test(&self, root: &Path, content: ContentKey, text: DocumentText) {
        self.keep(root, content, text);
    }

    /// Read bytes already opened and hashed by the caller. `None` means the
    /// request is still in the queue or in the reader, not that it failed.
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
        let flight = {
            let mut worker = self.worker.lock().unwrap();
            let worker = self.ensure_worker(&mut worker)?;
            let mut pending = worker.pending.lock().unwrap();
            if let Some(flight) = pending.get(&key) {
                Arc::clone(flight)
            } else {
                let flight = Arc::new(Flight::default());
                worker
                    .tx
                    .send(Job::Read(ReadJob {
                        key: key.clone(),
                        request,
                        bytes,
                        flight: Arc::clone(&flight),
                    }))
                    .map_err(|_| ended("document reader supervisor ended"))?;
                pending.insert(key, Arc::clone(&flight));
                flight
            }
        };
        flight.wait_until(deadline)
    }

    /// Prepare a replacement in the reader process. This never writes the file.
    /// `None` means the caller stopped waiting without getting a replacement.
    pub fn edit(
        &self,
        format: Format,
        bytes: Vec<u8>,
        request: EditRequest<'_>,
        deadline: Instant,
    ) -> Result<Option<EditedDocument>, EditRefusal> {
        let limits = Limits::default();
        crate::edit::check_request(format, bytes.len(), request, &limits)?;
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let (tx, rx) = mpsc::channel();
        {
            let mut worker = self.worker.lock().unwrap();
            self.ensure_worker(&mut worker)?
                .tx
                .send(Job::Edit(EditJob {
                    request: wire::Request { format, limits },
                    bytes,
                    edit: wire::EditText {
                        old: request.old.into(),
                        new: request.new.into(),
                    },
                    deadline,
                    answer: tx,
                }))
                .map_err(|_| EditRefusal::ReaderEnded)?;
        }
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(answer) => answer.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() >= deadline => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(EditRefusal::ReaderEnded),
        }
    }

    fn ensure_worker<'a>(
        &self,
        worker: &'a mut Option<Worker>,
    ) -> Result<&'a Worker, DocumentError> {
        if worker.is_none() {
            *worker = Some(
                Worker::start(self.idle_timeout, self.document_timeout)
                    .map_err(|_| ended("could not start document reader supervisor"))?,
            );
        }
        Ok(worker.as_ref().unwrap())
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

enum Job {
    Read(ReadJob),
    Edit(EditJob),
}

struct ReadJob {
    key: Key,
    request: wire::Request,
    bytes: Vec<u8>,
    flight: Arc<Flight>,
}

struct EditJob {
    request: wire::Request,
    bytes: Vec<u8>,
    edit: wire::EditText,
    deadline: Instant,
    answer: mpsc::Sender<wire::EditAnswer>,
}

type Pending = Arc<Mutex<HashMap<Key, Arc<Flight>>>>;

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
        let ReadJob {
            key,
            request,
            bytes,
            flight,
        } = match job {
            Job::Read(read) => read,
            Job::Edit(edit) => {
                edit_in_child(edit, &mut child, timeout);
                continue;
            }
        };
        let answer = key.get().unwrap_or_else(|| {
            read_and_keep(&key, request, bytes, &mut child, timeout, &mut writes)
        });
        flight.publish(answer);
        pending.lock().unwrap().remove(&key);
    }
}

fn edit_in_child(job: EditJob, child: &mut Option<transport::Reader>, timeout: Duration) {
    if Instant::now() >= job.deadline {
        return;
    }
    let deadline = Instant::now() + timeout;
    let answer = match ready_child(child, deadline)
        .and_then(|reader| reader.edit(job.request, job.bytes, job.edit, deadline))
    {
        Ok(answer) => answer,
        Err(_) => {
            *child = None;
            Err(EditRefusal::ReaderEnded)
        }
    };
    if let Err(
        kind @ (EditRefusal::ProofRead | EditRefusal::ProofText | EditRefusal::ProofStructure),
    ) = &answer
    {
        aft_base::slog_warn!("document edit proof failed: {kind:?}");
    }
    let _ = job.answer.send(answer);
}

fn ready_child(
    child: &mut Option<transport::Reader>,
    deadline: Instant,
) -> Result<&mut transport::Reader, DocumentError> {
    if child.as_mut().is_some_and(transport::Reader::ended) {
        *child = None;
    }
    if child.is_none() {
        *child = Some(
            transport::Reader::start(deadline)
                .map_err(|_| ended("could not launch document reader"))?,
        );
    }
    Ok(child.as_mut().unwrap())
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
        // A setup failure says nothing about these bytes. Unlike a reader
        // lost during extraction, it must not poison the document cache.
        let result = ready_child(child, deadline)?.read(request, bytes, deadline);
        if matches!(result, Err(DocumentError::ReaderEnded { .. })) {
            *child = None;
        }
        result
    };
    key.put(&answer, writes);
    answer
}
