use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use super::super::{ready_child, transport, wire, DocumentReader, Job, Pending};
use super::pixels::Picture;
use super::recogniser::{Ended, Supervisor};
#[cfg(any(target_os = "linux", windows))]
use super::PortablePaths;
use super::{scans_can_fill, version, ScanInput, ScanUnavailable};
use crate::cache::{Key, Writes};
use crate::scans::ScanPage;
use crate::{DocumentText, Format, Limits};
use std::{sync::Arc, time::Instant};

const RECOGNISER_IDLE: Duration = Duration::from_secs(30);
static FOREGROUND: AtomicU64 = AtomicU64::new(0);

pub(in crate::process) fn foreground() {
    FOREGROUND.fetch_add(1, Ordering::Relaxed);
}

type ScanKey = (Key, u32);
type ScanFlights = Arc<Mutex<HashMap<ScanKey, Arc<Flight>>>>;
static LAST_ENDED: Mutex<Option<(ScanKey, Ended)>> = Mutex::new(None);

#[derive(Default)]
struct Flight {
    result: Mutex<Option<Option<Arc<DocumentText>>>>,
    done: Condvar,
}

impl Flight {
    fn wait(&self, deadline: Instant) -> Option<Arc<DocumentText>> {
        let (answer, _) = self
            .done
            .wait_timeout_while(
                self.result.lock().unwrap(),
                deadline.saturating_duration_since(Instant::now()),
                |result| result.is_none(),
            )
            .unwrap();
        answer.clone().flatten()
    }

    fn finish(&self, answer: Option<Arc<DocumentText>>) {
        *self.result.lock().unwrap() = Some(answer);
        self.done.notify_all();
    }
}

struct Dispatch {
    tx: mpsc::SyncSender<Work>,
    flights: ScanFlights,
}

struct Work {
    key: ScanKey,
    root: PathBuf,
    base: Arc<DocumentText>,
    bytes: Vec<u8>,
    idle_epoch: Option<u64>,
    geometry: bool,
    reader: (Pending, mpsc::Sender<Job>),
    answer: Arc<Flight>,
    #[cfg(any(target_os = "linux", windows))]
    prepare: fn(&std::path::Path) -> Result<Option<PortablePaths>, ScanUnavailable>,
    #[cfg(any(target_os = "linux", windows))]
    model_storage: PathBuf,
}

impl DocumentReader {
    #[cfg(any(target_os = "linux", windows))]
    pub fn scan_unavailable(
        &self,
        cache: &std::path::Path,
        format: Format,
        content: aft_store::ContentKey,
        page: u32,
    ) -> Option<ScanUnavailable> {
        let key = Key::new(cache, format, content);
        let last = LAST_ENDED.lock().unwrap();
        match last.as_ref() {
            Some(((old, number), Ended::Unavailable(reason))) if old == &key && *number == page => {
                Some(*reason)
            }
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub fn scan_unavailable(
        &self,
        _: &std::path::Path,
        _: Format,
        _: aft_store::ContentKey,
        _: u32,
    ) -> Option<ScanUnavailable> {
        None
    }

    /// Counts, confidence and fixed error labels for tests of the recogniser.
    #[doc(hidden)]
    pub fn scan_measurement(
        &self,
        cache: &std::path::Path,
        content: aft_store::ContentKey,
        page: u32,
    ) -> (Option<String>, usize, Option<f32>, Option<f64>) {
        let key = Key::new(cache, Format::Pdf, content);
        let layer = key.scans(version());
        let (error, metrics) = match layer.as_ref().and_then(|layer| layer.0.get(&page)) {
            Some(ScanPage::Failed(reason)) => (Some(reason.to_string()), None),
            Some(ScanPage::Rejected(metrics) | ScanPage::Text { metrics, .. }) => {
                (None, Some(metrics))
            }
            Some(_) => (None, None),
            None => {
                let transient = LAST_ENDED.lock().unwrap();
                (
                    transient.as_ref().and_then(|((old, number), reason)| {
                        (old == &key && *number == page).then(|| reason.to_string())
                    }),
                    None,
                )
            }
        };
        let metrics = metrics.copied().unwrap_or_default();
        (error, metrics.lines, metrics.lowest, metrics.covered)
    }

    /// Bounds the caller's wait, not the recogniser's page. Cold recognition
    /// can finish and publish after the caller has received a reply.
    pub fn read_scan(&self, input: ScanInput<'_>) -> Option<Arc<DocumentText>> {
        self.read_scan_with(input, false)
    }

    /// Refresh a legacy scan on a foreground open that needs line rectangles.
    pub fn read_scan_geometry(&self, input: ScanInput<'_>) -> Option<Arc<DocumentText>> {
        let geometry = !input.idle;
        self.read_scan_with(input, geometry)
    }

    fn read_scan_with(&self, input: ScanInput<'_>, geometry: bool) -> Option<Arc<DocumentText>> {
        #[cfg(any(target_os = "linux", windows))]
        let prepare = input.prepare;
        let ScanInput {
            root,
            content,
            bytes,
            base,
            page,
            idle,
            deadline,
            ..
        } = input;
        if Instant::now() >= deadline
            || !base.format.supports_scans()
            || bytes.len() as u64 > Limits::default().file_bytes
            || (base.format.is_picture() && bytes.len() as u64 > crate::PICTURE_FILE_BYTES)
            || !base
                .scan_candidates()
                .any(|candidate| candidate.number == page)
            || (idle && !scans_can_fill())
        {
            return None;
        }
        if !idle {
            foreground();
        }
        let key = Key::new(root, base.format, content);
        if let Some(layer) = key.scans(version()).filter(|layer| {
            layer
                .0
                .get(&page)
                .is_some_and(|page| !geometry || !page.needs_geometry())
        }) {
            return layer.apply(&base).map(Arc::new);
        }
        let key = (key, page);
        static DISPATCH: OnceLock<Option<Dispatch>> = OnceLock::new();
        let dispatch = DISPATCH.get_or_init(Dispatch::start).as_ref()?;
        let flight = {
            let mut flights = dispatch.flights.lock().unwrap();
            if let Some(flight) = flights.get(&key) {
                Arc::clone(flight)
            } else {
                if idle && !flights.is_empty() {
                    return None;
                }
                let answer = Arc::new(Flight::default());
                dispatch
                    .tx
                    .try_send(Work {
                        key: key.clone(),
                        root: root.into(),
                        base,
                        bytes: bytes.to_vec(),
                        idle_epoch: idle.then(|| FOREGROUND.load(Ordering::Relaxed)),
                        geometry,
                        reader: self.worker().ok()?,
                        answer: Arc::clone(&answer),
                        #[cfg(any(target_os = "linux", windows))]
                        prepare,
                        #[cfg(any(target_os = "linux", windows))]
                        model_storage: input.model_storage.into(),
                    })
                    .ok()?;
                flights.insert(key, Arc::clone(&answer));
                answer
            }
        };
        flight.wait(deadline)
    }
}

impl Dispatch {
    fn start() -> Option<Self> {
        // Two waiting pages bound the bytes held on behalf of callers
        // who already went away. Idle scans don't wait behind this queue.
        let (tx, rx) = mpsc::sync_channel::<Work>(2);
        let flights: ScanFlights = Arc::default();
        let pending = Arc::clone(&flights);
        std::thread::Builder::new()
            .name("scan-supervisor".into())
            .spawn(move || {
                let mut reader = Supervisor::default();
                let mut writes = Writes::default();
                loop {
                    let work = match rx.recv_timeout(RECOGNISER_IDLE) {
                        Ok(work) => work,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            reader.retire();
                            let Ok(work) = rx.recv() else { break };
                            work
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    let key = work.key.clone();
                    let answer = Arc::clone(&work.answer);
                    let result = work.run(&mut reader, &mut writes);
                    pending.lock().unwrap().remove(&key);
                    answer.finish(result);
                }
            })
            .ok()?;
        Some(Self { tx, flights })
    }
}

impl Work {
    fn run(self, recogniser: &mut Supervisor, writes: &mut Writes) -> Option<Arc<DocumentText>> {
        #[cfg(any(target_os = "linux", windows))]
        let prepare = self.prepare;
        let Self {
            key: (key, page),
            root,
            base,
            bytes,
            idle_epoch,
            geometry,
            reader,
            ..
        } = self;
        let mut current = key.scans(version()).unwrap_or_default();
        if current
            .0
            .get(&page)
            .is_some_and(|page| !geometry || !page.needs_geometry())
        {
            return current.apply(&base).map(Arc::new);
        }
        let keep_running = idle_check(idle_epoch);
        if !keep_running() {
            return None;
        }
        let deadline = Instant::now() + super::super::DOCUMENT_TIMEOUT;
        let picture = request_raster(reader, bytes, base.format, page, deadline, idle_epoch)?;
        let page_result = match picture {
            Picture::Blank => ScanPage::Blank,
            Picture::Unreadable => ScanPage::Unreadable,
            Picture::Image(pixels) => {
                if !keep_running() {
                    return None;
                }
                #[cfg(any(target_os = "linux", windows))]
                let result = recogniser.read(
                    &root,
                    idle_epoch.is_some(),
                    || prepare(&self.model_storage),
                    pixels,
                    &keep_running,
                );
                #[cfg(target_os = "macos")]
                let result = recogniser.read(&root, idle_epoch.is_some(), pixels, &keep_running);
                match result {
                    Ok(Some(result)) => result,
                    Ok(None) => {
                        #[cfg(any(target_os = "linux", windows))]
                        {
                            // A pending retry must not show an earlier provisioning error.
                            let mut last = LAST_ENDED.lock().unwrap();
                            if matches!(last.as_ref(), Some(((old, number), Ended::Unavailable(_))) if old == &key && *number == page)
                            {
                                *last = None;
                            }
                        }
                        return None;
                    }
                    Err(reason) => {
                        *LAST_ENDED.lock().unwrap() = Some(((key, page), reason));
                        if !recogniser.disabled() {
                            return None;
                        }
                        // This process has stopped trying; show the ordinary
                        // gap but don't save it as a verdict about the page.
                        current.0.insert(page, ScanPage::Unreadable);
                        return current.apply(&base).map(Arc::new);
                    }
                }
            }
        };
        let page_result = if base.format.is_picture() {
            page_result.for_picture()
        } else {
            page_result
        };
        // The character count helps classify pictures but is not part of the
        // saved scan format.
        let page_result = page_result.without_character_count();
        key.keep_scan(version(), page, page_result.clone(), &base, writes)
            .unwrap_or_else(|_| {
                current.0.insert(page, page_result);
                current
            })
            .apply(&base)
            .map(Arc::new)
    }
}

pub(super) fn request_raster(
    reader: (Pending, mpsc::Sender<Job>),
    bytes: Vec<u8>,
    format: Format,
    page: u32,
    deadline: Instant,
    idle_epoch: Option<u64>,
) -> Option<Picture> {
    let request = wire::Request {
        format,
        limits: Limits::default(),
        scan: Some(wire::ScanRequest {
            page,
            idle: idle_epoch.is_some(),
        }),
    };
    let (answer, pixels) = mpsc::channel();
    let (pending, send) = reader;
    {
        let mut queue = pending.wait_for_room(
            bytes.len(),
            super::super::MAX_QUEUED_BYTES,
            deadline,
            |_| false,
        );
        if !queue.has_room(bytes.len(), super::super::MAX_QUEUED_BYTES)
            || (idle_epoch.is_some() && queue.bytes != 0)
        {
            return None;
        }
        let size = bytes.len();
        send.send(Job::Scan(RasterJob {
            request,
            bytes,
            deadline,
            idle_epoch,
            answer,
        }))
        .ok()?;
        queue.bytes += size;
    }
    pixels
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
}

fn idle_check(epoch: Option<u64>) -> impl Fn() -> bool {
    let power = Cell::new((Instant::now(), epoch.is_none() || scans_can_fill()));
    move || {
        let Some(epoch) = epoch else { return true };
        if FOREGROUND.load(Ordering::Relaxed) != epoch {
            return false;
        }
        let (checked, mut plugged_in) = power.get();
        if checked.elapsed() >= Duration::from_millis(250) {
            plugged_in = scans_can_fill();
            power.set((Instant::now(), plugged_in));
        }
        plugged_in
    }
}

pub(in crate::process) struct RasterJob {
    request: wire::Request,
    pub(in crate::process) bytes: Vec<u8>,
    deadline: Instant,
    idle_epoch: Option<u64>,
    answer: mpsc::Sender<Option<Picture>>,
}

pub(in crate::process) fn render(
    job: RasterJob,
    child: &mut Option<transport::Reader>,
    timeout: Duration,
) {
    let deadline = job.deadline.min(Instant::now() + timeout);
    let keep_running = idle_check(job.idle_epoch);
    if Instant::now() >= deadline || !keep_running() {
        return;
    }
    #[cfg(target_os = "macos")]
    if job.request.format == Format::Heic {
        let picture =
            super::heic::raster(job.bytes, job.idle_epoch.is_some(), deadline, &keep_running);
        let _ = job.answer.send(picture);
        return;
    }
    let result = ready_child(child, deadline)
        .and_then(|reader| reader.scan(job.request, job.bytes, deadline, &keep_running));
    if job.idle_epoch.is_some() || !matches!(&result, Ok(Some(_))) {
        // An idle raster request lowers the child thread's operating-system
        // priority. A subsequent tool should get a foreground reader.
        *child = None;
    }
    let _ = job.answer.send(match result {
        Ok(result) => result,
        Err(_) if !keep_running() => None,
        Err(_) => Some(Picture::Unreadable),
    });
}
