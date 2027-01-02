//! Confined readers for documents and picture attachments.

mod child;
mod media;
mod platform;
pub(crate) mod scan;
mod transport;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use aft_store::ContentKey;

use crate::cache::{Cached, Key, Writes};
use crate::{
    DocumentError, DocumentText, EditAuthor, EditRefusal, EditRequest, EditedDocument, Format,
    Limits,
};

#[cfg(unix)]
#[doc(hidden)]
pub use child::probe_confinement;
pub(crate) use child::recover_pdf;
pub use child::{run_entry, ENTRY_ARG};
pub use media::{
    decode_picture, picture_is_opaque, resized_picture_dimensions, shrink_picture, DecodedPicture,
    MediaFormat, INLINE_PICTURE_SIDE,
};
#[cfg(feature = "test-support")]
pub use media::{decode_picture_for_unit_test, decode_pictures_in_this_process_for_test};
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use scan::heic::{
    decode_media, run_entry as run_heic_decoder_entry, DecodedHeic,
    ENTRY_ARG as HEIC_DECODER_ENTRY_ARG,
};
#[cfg(target_os = "macos")]
pub use scan::verify_recogniser_box;
pub use scan::SUPPORTED as SCANS_SUPPORTED;
#[cfg(all(feature = "test-support", any(target_os = "linux", windows)))]
pub use scan::{measure_recogniser, measure_recogniser_start};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use scan::{run_recogniser_entry, RECOGNISER_ENTRY_ARG};
pub use scan::{scans_can_fill, ScanInput, ScanUnavailable};
#[cfg(any(target_os = "linux", windows))]
pub use scan::{PortableModels, PortablePaths};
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
    writes: Arc<Mutex<Writes>>,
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
            writes: Arc::default(),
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

    /// Keep a verified reading under the key of the file that produced it.
    pub fn keep(&self, root: &Path, content: ContentKey, text: DocumentText) {
        Key::new(root, text.format, content).put(&Ok(Arc::new(text)), &mut Default::default());
    }

    /// Add the current recogniser's saved text after the caller has checked
    /// access to the original document. Never write the merged view back as
    /// native text; it may differ across versions and settings.
    pub fn with_saved_scans(
        &self,
        root: &Path,
        content: ContentKey,
        base: Arc<DocumentText>,
    ) -> Arc<DocumentText> {
        self.with_saved_scans_for_open(root, content, base).0
    }

    /// Also return the unreadable pages eligible for one foreground retry.
    pub fn with_saved_scans_for_open(
        &self,
        root: &Path,
        content: ContentKey,
        base: Arc<DocumentText>,
    ) -> (Arc<DocumentText>, BTreeSet<u32>) {
        if !crate::SCANS_SUPPORTED || base.scan_candidates().next().is_none() {
            return (base, BTreeSet::new());
        }
        let Some(layer) = Key::new(root, base.format, content).scans(scan::version()) else {
            return (base, BTreeSet::new());
        };
        let merged = layer.apply(&base).map_or(base, Arc::new);
        (merged, layer.reader_failed_pages)
    }

    pub fn scan_summary(
        &self,
        root: &Path,
        format: Format,
        content: ContentKey,
    ) -> Option<crate::ScanSummary> {
        if !crate::SCANS_SUPPORTED {
            return None;
        }
        Key::new(root, format, content).scan_summary(scan::version())
    }

    #[cfg(feature = "test-support")]
    pub fn keep_for_test(&self, root: &Path, content: ContentKey, text: DocumentText) {
        self.keep(root, content, text);
    }

    /// Let a harness invoking tool handlers in-process use the actual reader
    /// binary rather than trying to re-execute the test harness as a reader.
    #[cfg(all(feature = "test-support", not(test)))]
    pub fn set_executable_for_test(path: std::path::PathBuf) {
        let installed = transport::TEST_EXECUTABLE.get_or_init(|| path.clone());
        assert_eq!(installed, &path);
    }

    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    pub fn keep_scan_for_test(
        &self,
        root: &Path,
        content: ContentKey,
        base: &DocumentText,
        page: u32,
        text: &str,
    ) {
        use crate::scans::{ScanMetrics, ScanPage};
        let scan = if text.is_empty() {
            ScanPage::Blank
        } else {
            ScanPage::Text {
                text: text.into(),
                partial: false,
                metrics: ScanMetrics::default(),
                geometry: None,
            }
        };
        Key::new(root, base.format, content)
            .keep_scan(scan::version(), page, scan, base, &mut Writes::default())
            .unwrap();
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
        self.read_file(root, format, content, bytes, deadline, false)?
            .transpose()
    }

    /// Return the reading in hand, distinguishing an unreadable document from
    /// a supervisor or launch failure that says nothing about its contents.
    /// With `checked_cache` the caller already missed the cache while loading
    /// the source and will keep the reply if it is still waiting for it.
    pub fn read_for_search(
        &self,
        root: &Path,
        format: Format,
        content: ContentKey,
        bytes: Vec<u8>,
        deadline: Instant,
        checked_cache: bool,
    ) -> Result<Option<Result<Arc<DocumentText>, DocumentError>>, DocumentError> {
        self.read_file(root, format, content, bytes, deadline, checked_cache)
    }

    fn read_file(
        &self,
        root: &Path,
        format: Format,
        content: ContentKey,
        bytes: Vec<u8>,
        deadline: Instant,
        checked_cache: bool,
    ) -> Result<Option<Cached>, DocumentError> {
        if format.is_picture() && bytes.len() as u64 > crate::PICTURE_FILE_BYTES {
            return Err(DocumentError::FileTooLarge {
                limit: crate::PICTURE_FILE_BYTES,
            });
        }
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        scan::foreground();
        let limits = Limits::default();
        let request = wire::Request::native(format, limits);
        let key = Key::new(root, format, content);
        if checked_cache && Instant::now() >= deadline {
            return Ok(None);
        }
        let (pending, tx) = self.worker()?;
        let (flight, owner) = {
            let mut queue = pending.wait_for_room(bytes.len(), self.queued_bytes, deadline, |q| {
                q.flights.contains_key(&key)
            });
            if let Some(flight) = queue.flights.get(&key) {
                (Arc::clone(flight), false)
            } else if !queue.has_room(bytes.len(), self.queued_bytes) {
                return Ok(None);
            } else {
                let size = bytes.len();
                let flight = Arc::new(Flight::default());
                tx.send(Job::Read(ReadJob {
                    key: key.clone(),
                    request,
                    bytes,
                    flight: Arc::clone(&flight),
                    publish_by: checked_cache.then_some(deadline),
                }))
                .map_err(|_| ended("document reader supervisor ended"))?;
                queue.bytes += size;
                queue.flights.insert(key.clone(), Arc::clone(&flight));
                (flight, true)
            }
        };
        let Some(reply) = flight.wait_until(deadline)? else {
            return Ok(None);
        };
        if owner && reply.save_in_caller {
            let publication = OwnedFlight(pending, key);
            let answer = reply.answer.clone();
            let writes = Arc::clone(&self.writes);
            // Cache I/O is optional. Do not lose the reading in hand or overrun
            // the caller's deadline if publication runs into a slow volume.
            let _ = aft_base::bounded_io::with_optional_read(|| {
                aft_base::bounded_io::run(root, Some(deadline), move |_| {
                    publication.save(&answer, &writes);
                    Ok(())
                })
            });
        }
        Ok(Some(reply.answer))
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
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        scan::foreground();
        let limits = Limits::default();
        crate::edit::check_request(format, bytes.len(), request, &limits)?;
        if request
            .changes
            .is_some_and(|changes| changes.len() > wire::MAX_CHANGES)
        {
            return Err(EditRefusal::Limit);
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        // The child's Word settings decide whether attribution matters. Pass an
        // invalid author in bounded space rather than rejecting a direct edit.
        let author = request.author.map(|author| {
            if author.fits_transport() {
                author
            } else {
                EditAuthor { name: "", date: "" }
            }
        });
        let size = bytes.len()
            + request.old.len()
            + request.new.len()
            + author.map_or(0, |author| author.name.len() + author.date.len())
            + request.changes.map_or(0, std::mem::size_of_val);
        let (pending, jobs) = self.worker()?;
        let (tx, rx) = mpsc::channel();
        {
            let mut queue = pending.wait_for_room(size, self.queued_bytes, deadline, |_| false);
            if !queue.has_room(size, self.queued_bytes) {
                return Ok(None);
            }
            jobs.send(Job::Edit(EditJob {
                request: wire::Request::native(format, limits),
                bytes,
                edit: wire::EditText {
                    old: request.old.into(),
                    new: request.new.into(),
                    author: author.map(|author| (author.name.into(), author.date.into())),
                    changes: request.changes.map(<[_]>::to_vec),
                },
                deadline,
                answer: tx,
            }))
            .map_err(|_| EditRefusal::ReaderEnded)?;
            queue.bytes += size;
        }
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(answer) => answer.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() >= deadline => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(EditRefusal::ReaderEnded),
        }
    }

    /// The queue and its sender, with the supervisor started if needed.
    fn worker(&self) -> Result<(Pending, mpsc::Sender<Job>), DocumentError> {
        let mut worker = self.worker.lock().unwrap();
        if worker.is_none() {
            *worker = Some(
                Worker::start(
                    self.idle_timeout,
                    self.document_timeout,
                    Arc::clone(&self.writes),
                )
                .map_err(|_| ended("could not start document reader supervisor"))?,
            );
        }
        let worker = worker.as_ref().unwrap();
        Ok((Arc::clone(&worker.pending), worker.tx.clone()))
    }
}

fn ended(what: &str) -> DocumentError {
    DocumentError::ReaderEnded { what: what.into() }
}

#[derive(Default)]
struct Flight {
    answer: Mutex<Option<Result<Reply, DocumentError>>>,
    complete: Condvar,
}

#[derive(Clone)]
struct Reply {
    answer: Cached,
    save_in_caller: bool,
}

impl Flight {
    fn wait_until(&self, deadline: Instant) -> Result<Option<Reply>, DocumentError> {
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

    fn publish(&self, answer: Result<Cached, DocumentError>) {
        *self.answer.lock().unwrap() = Some(answer.map(|answer| Reply {
            answer,
            save_in_caller: false,
        }));
        self.complete.notify_all();
    }

    /// Make the caller which queued this flight responsible for its cache
    /// write. Test its deadline under the same lock used to wait for a reply:
    /// once the caller can leave without a reply, the supervisor must save it.
    fn publish_to_caller(&self, answer: &Cached, deadline: Instant) -> bool {
        let mut reply = self.answer.lock().unwrap();
        if Instant::now() >= deadline {
            return false;
        }
        *reply = Some(Ok(Reply {
            answer: answer.clone(),
            save_in_caller: true,
        }));
        self.complete.notify_all();
        true
    }
}

struct RetireFlight<'a>(&'a Pending, &'a Key);

impl Drop for RetireFlight<'_> {
    fn drop(&mut self) {
        retire_flight(self.0, self.1);
    }
}

struct OwnedFlight(Pending, Key);

impl OwnedFlight {
    fn save(self, answer: &Cached, writes: &Mutex<Writes>) {
        self.1.put_shared(answer, writes);
    }
}

impl Drop for OwnedFlight {
    fn drop(&mut self) {
        retire_flight(&self.0, &self.1);
    }
}

fn retire_flight(pending: &Pending, key: &Key) {
    pending.queue.lock().unwrap().flights.remove(key);
    // A caller without room may have waited for this very document.
    pending.room.notify_all();
}

enum Job {
    Read(ReadJob),
    Edit(EditJob),
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Scan(scan::RasterJob),
}

impl Job {
    /// What it holds in memory while it waits.
    fn size(&self) -> usize {
        match self {
            Self::Read(job) => job.bytes.len(),
            Self::Edit(job) => {
                job.bytes.len()
                    + job.edit.old.len()
                    + job.edit.new.len()
                    + job
                        .edit
                        .author
                        .as_ref()
                        .map_or(0, |(name, date)| name.len() + date.len())
                    + job.edit.changes.as_deref().map_or(0, std::mem::size_of_val)
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Self::Scan(job) => job.bytes.len(),
        }
    }
}

struct ReadJob {
    key: Key,
    request: wire::Request,
    bytes: Vec<u8>,
    flight: Arc<Flight>,
    publish_by: Option<Instant>,
}

struct EditJob {
    request: wire::Request,
    bytes: Vec<u8>,
    edit: wire::EditText,
    deadline: Instant,
    answer: mpsc::Sender<wire::EditAnswer>,
}

type Pending = Arc<Waiting>;

#[derive(Default)]
struct Waiting {
    queue: Mutex<Queue>,
    /// The reader took a document out of the queue.
    room: Condvar,
}

impl Waiting {
    /// Wait until `bytes` more fit into the queue, `enough` is true, or the
    /// deadline passes. The caller looks which of them it was.
    fn wait_for_room(
        &self,
        bytes: usize,
        limit: usize,
        deadline: Instant,
        enough: impl Fn(&Queue) -> bool,
    ) -> MutexGuard<'_, Queue> {
        let wait = deadline.saturating_duration_since(Instant::now());
        let (queue, _) = self
            .room
            .wait_timeout_while(self.queue.lock().unwrap(), wait, |queue| {
                !enough(queue) && !queue.has_room(bytes, limit)
            })
            .unwrap();
        queue
    }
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
    fn start(
        idle_timeout: Duration,
        document_timeout: Duration,
        writes: Arc<Mutex<Writes>>,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let pending = Pending::default();
        let jobs = Arc::clone(&pending);
        thread::Builder::new()
            .name("document-supervisor".into())
            .spawn(move || {
                run_queue(rx, &jobs, idle_timeout, document_timeout, &writes);
            })?;
        Ok(Self { pending, tx })
    }
}

fn run_queue(
    rx: mpsc::Receiver<Job>,
    pending: &Pending,
    idle: Duration,
    timeout: Duration,
    writes: &Mutex<Writes>,
) {
    let mut child = None;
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
        pending.queue.lock().unwrap().bytes -= job.size();
        pending.room.notify_all();
        let ReadJob {
            key,
            request,
            bytes,
            flight,
            publish_by,
        } = match job {
            Job::Read(read) => read,
            Job::Edit(edit) => {
                edit_in_child(edit, &mut child, timeout);
                continue;
            }
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Job::Scan(scan) => {
                scan::render(scan, &mut child, timeout);
                continue;
            }
        };
        if publish_by.is_none() {
            if let Some(answer) = key.get() {
                let _retire = RetireFlight(pending, &key);
                flight.publish(Ok(answer));
                continue;
            }
        }
        let answer = read_in_child(request, bytes, &mut child, timeout);
        if let Ok(answer) = &answer {
            if publish_by.is_some_and(|deadline| flight.publish_to_caller(answer, deadline)) {
                // Keep the flight available to other callers until the owner
                // publishes the cache entry and retires it.
                continue;
            }
            key.put_shared(answer, writes);
        }
        let _retire = RetireFlight(pending, &key);
        flight.publish(answer);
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
    let failed_proof = match &answer {
        Err(EditRefusal::ProofRead) => Some("proof_read"),
        Err(EditRefusal::ProofText) => Some("proof_text"),
        Err(EditRefusal::ProofStructure) => Some("proof_structure"),
        _ => None,
    };
    if let Some(reason) = failed_proof {
        tracing::warn!(
            reason,
            "a changed document didn't read back as intended, so it wasn't written"
        );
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
                .map_err(|error| ended(&format!("could not launch document reader: {error}")))?,
        );
    }
    Ok(child.as_mut().unwrap())
}

fn read_in_child(
    request: wire::Request,
    bytes: Vec<u8>,
    child: &mut Option<transport::Reader>,
    timeout: Duration,
) -> Result<Cached, DocumentError> {
    let file_limit = request.limits.file_bytes;
    let answer = if bytes.len() as u64 > file_limit {
        Err(DocumentError::FileTooLarge { limit: file_limit })
    } else {
        let deadline = Instant::now() + timeout;
        #[cfg(target_os = "macos")]
        if request.format == Format::Heic {
            return scan::heic::describe(bytes, request.limits, deadline)
                .map(|result| result.map(Arc::new));
        }
        // A setup failure says nothing about these bytes. Unlike a reader
        // lost during extraction, it must not poison the document cache.
        let result = ready_child(child, deadline)?.read(request, bytes, deadline);
        if matches!(result, Err(DocumentError::ReaderEnded { .. })) {
            *child = None;
        }
        result
    };
    Ok(answer)
}
