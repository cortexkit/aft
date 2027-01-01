//! Foreground-only scan upgrades. A reader can stop waiting without cancelling
//! the page it explicitly opened; no indexing or idle scan calls this module.

mod engine;

use std::{
    collections::{HashMap, HashSet},
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use aft_documents::{
    page_model::{self, Kind, Layout, Reading, SavedPage},
    process::ScanInput,
    DocumentReader, DocumentText,
};
use aft_store::ContentKey;

use self::engine::{Availability, Engine};
use crate::synapse_embed::page_transport::Fault;

const PAGE_DEADLINE: Duration = Duration::from_secs(90);
const QUEUED_PAGES: usize = 2;
const MAX_ENGINES: usize = 4;
const MAX_CHATS: usize = 2048;

pub struct OpenPage {
    pub cache: PathBuf,
    pub connection: PathBuf,
    pub content: ContentKey,
    pub base: Arc<DocumentText>,
    pub pdf: Arc<Vec<u8>>,
    pub number: u32,
    pub session: ContentKey,
    #[cfg(any(target_os = "linux", windows))]
    pub model_storage: PathBuf,
}

#[derive(Clone, Default)]
pub struct Outcome {
    pub pending_tables: usize,
    pub checking: bool,
    pub offer: Option<String>,
    pub saved: bool,
}

#[derive(Default)]
struct Flight {
    pending: AtomicUsize,
    installed: AtomicBool,
    done: Mutex<Option<Outcome>>,
    ready: Condvar,
}

type Key = (PathBuf, PathBuf, ContentKey, u32);
type Flights = Mutex<HashMap<Key, Arc<Flight>>>;

struct Dispatch {
    tx: mpsc::SyncSender<(Key, OpenPage, Arc<Flight>)>,
    flights: Arc<Flights>,
}

/// This API has no idle path and receives only bytes already opened and
/// admitted by the document tool. A missing or full worker is a plain scan.
pub fn open(page: OpenPage, wait_until: Instant) -> Outcome {
    static DISPATCH: OnceLock<Option<Dispatch>> = OnceLock::new();
    let Some(dispatch) = DISPATCH.get_or_init(Dispatch::start) else {
        return Outcome::default();
    };
    let session = page.session;
    let mut outcome = dispatch.open(page, wait_until);
    if outcome.offer.is_some() && !first_offer(session) {
        outcome.offer = None;
    }
    outcome
}

fn first_offer(session: ContentKey) -> bool {
    static CHATS: OnceLock<Mutex<HashSet<ContentKey>>> = OnceLock::new();
    let mut chats = CHATS.get_or_init(Default::default).lock().unwrap();
    // At capacity, prefer no offer to forgetting that we've already offered it.
    chats.len() < MAX_CHATS && chats.insert(session)
}

impl Dispatch {
    fn start() -> Option<Self> {
        let mut engines = HashMap::<PathBuf, Engine>::new();
        Self::start_with(move |page, flight| {
            let connection = page.connection.clone();
            let engine = engines.remove(&connection);
            if engine.is_none() && engines.len() >= MAX_ENGINES {
                engines.clear();
            }
            let Some(mut engine) = engine.or_else(|| Engine::new(&connection)) else {
                return Outcome::default();
            };
            let outcome = run(page, flight, &mut engine);
            // Only reuse an engine that returned normally from this page.
            engines.insert(connection, engine);
            outcome
        })
    }

    fn start_with(
        mut run: impl FnMut(OpenPage, &Flight) -> Outcome + Send + 'static,
    ) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<(Key, OpenPage, Arc<Flight>)>(QUEUED_PAGES);
        let flights: Arc<Flights> = Arc::default();
        let active = Arc::clone(&flights);
        std::thread::Builder::new()
            .name("scan-page-model".into())
            .spawn(move || {
                while let Ok((key, page, flight)) = rx.recv() {
                    let result =
                        catch_unwind(AssertUnwindSafe(|| run(page, &flight))).unwrap_or_default();
                    let mut flights = active.lock().unwrap();
                    flight.pending.store(0, Ordering::Release);
                    *flight.done.lock().unwrap() = Some(result);
                    flight.ready.notify_all();
                    flights.remove(&key);
                }
            })
            .ok()?;
        Some(Self { tx, flights })
    }

    fn open(&self, page: OpenPage, wait_until: Instant) -> Outcome {
        let key = (
            page.cache.clone(),
            page.connection.clone(),
            page.content,
            page.number,
        );
        let flight = {
            let mut flights = self.flights.lock().unwrap();
            if let Some(active) = flights.get(&key) {
                Arc::clone(active)
            } else {
                let flight = Arc::new(Flight::default());
                if self
                    .tx
                    .try_send((key.clone(), page, Arc::clone(&flight)))
                    .is_err()
                {
                    return Outcome::default();
                }
                flights.insert(key.clone(), Arc::clone(&flight));
                flight
            }
        };
        let (done, _) = flight
            .ready
            .wait_timeout_while(
                flight.done.lock().unwrap(),
                wait_until.saturating_duration_since(Instant::now()),
                |done| done.is_none(),
            )
            .unwrap();
        if let Some(result) = done.clone() {
            return result;
        }
        drop(done);
        let pending_tables = flight.pending.load(Ordering::Acquire);
        // A queued page can report that it is checking if the currently
        // running page on this same connection already found an installed model.
        let checking = pending_tables == 0
            && (flight.installed.load(Ordering::Acquire)
                || self.flights.lock().unwrap().iter().any(|(active, other)| {
                    active.1 == key.1 && other.installed.load(Ordering::Acquire)
                }));
        Outcome {
            pending_tables,
            checking,
            ..Outcome::default()
        }
    }
}

fn run(page: OpenPage, flight: &Flight, engine: &mut Engine) -> Outcome {
    let reader = DocumentReader::global();
    let deadline = Instant::now() + PAGE_DEADLINE;
    let simple = || reader.simple_page(&page.cache, page.content, page.number);
    let available = engine.availability(deadline);
    let (lane, fingerprint) = match available {
        Availability::None => return Outcome::default(),
        Availability::Download { name, bytes } => {
            return Outcome {
                offer: simple()
                    .filter(page_model::looks_like_table)
                    .map(|_| download_offer(&name, bytes)),
                ..Outcome::default()
            };
        }
        Availability::Installed { lane, fingerprint } => (lane, fingerprint),
    };
    flight.installed.store(true, Ordering::Release);
    if reader
        .saved_model_page(&page.cache, page.content, page.number)
        .is_some_and(|saved| {
            saved.fingerprint == fingerprint && saved.blocks_version == page_model::BLOCKS_VERSION
        })
    {
        return Outcome::default();
    }
    let simple = simple().or_else(|| {
        reader.read_scan_geometry(ScanInput {
            root: &page.cache,
            content: page.content,
            bytes: &page.pdf,
            base: Arc::clone(&page.base),
            page: page.number,
            idle: false,
            deadline,
            #[cfg(any(target_os = "linux", windows))]
            prepare: crate::scan_models::prepare,
            #[cfg(any(target_os = "linux", windows))]
            model_storage: &page.model_storage,
        })?;
        simple()
    });
    let Some(simple) = simple else {
        return Outcome::default();
    };
    let Some((raster, picture)) = reader
        .model_raster((*page.pdf).clone(), &page.base, page.number, deadline)
        .and_then(|raster| raster.layout(simple.turns))
    else {
        return Outcome::default();
    };
    let mut model = engine.for_page(lane, fingerprint.clone());
    let Ok(layout) = model.blocks(&picture, deadline) else {
        return Outcome::default();
    };
    let size = (picture.width, picture.height);
    let found = layout.len();
    let blocks = page_model::select_blocks(layout, size, simple.unknown_letters);
    flight.pending.store(
        blocks
            .iter()
            .filter(|block| block.kind == Kind::Table)
            .count(),
        Ordering::Release,
    );
    let mut readings = Vec::new();
    for &block in &blocks {
        if Instant::now() >= deadline {
            return Outcome::default();
        }
        if let Some(crop) = raster.crop(block.rect) {
            match model.read(&crop, block.kind, deadline) {
                Ok(Some(text)) => readings.push(Reading { block, text }),
                // The model always picks its likeliest next word, so the same
                // crop ends at the same limit or repetition every time. Only
                // another model, with its own fingerprint, can read it.
                Ok(None) => {}
                Err(_) => return Outcome::default(),
            }
        }
        if block.kind == Kind::Table {
            flight.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let joined = page_model::join(&simple, size, &readings);
    reader.keep_model_page(
        &page.cache,
        page.content,
        page.number,
        SavedPage {
            fingerprint,
            blocks_version: page_model::BLOCKS_VERSION,
            whole: readings.len() == found && joined.as_ref().is_some_and(|j| j.used_all),
            rendered: joined.map(|joined| joined.text),
            blocks: blocks.iter().map(|block| block.rect).collect(),
        },
        &page.base,
    );
    Outcome {
        saved: true,
        ..Outcome::default()
    }
}

fn download_offer(name: &str, bytes: u64) -> String {
    let gb = format!("{:.2}", bytes as f64 / 1e9);
    let gb = gb.trim_end_matches('0').trim_end_matches('.');
    format!("This page seems to have a table. AFT can read it as one with {name} ({gb} GB). The person can add it in CortexKit under Local AI Engine.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(connection: &str, number: u32) -> OpenPage {
        OpenPage {
            cache: "cache".into(),
            connection: connection.into(),
            content: ContentKey::of(b"invented bill"),
            base: Arc::new(
                aft_documents::TextBuilder::new(1000).finish(aft_documents::Format::Pdf, None),
            ),
            pdf: Arc::default(),
            number,
            session: ContentKey::of(b"chat"),
            #[cfg(any(target_os = "linux", windows))]
            model_storage: "model-cache".into(),
        }
    }

    #[test]
    fn page_model_panic_finishes_the_flight_and_keeps_the_worker_alive() {
        let mut calls = 0;
        let dispatch = Dispatch::start_with(move |_, _| {
            calls += 1;
            assert_ne!(calls, 1, "injected page panic");
            Outcome {
                saved: true,
                ..Outcome::default()
            }
        })
        .unwrap();
        let open = |number| {
            dispatch.open(
                page("local", number),
                Instant::now() + Duration::from_secs(2),
            )
        };
        let failed = open(1);
        assert!(!failed.saved && !failed.checking && failed.pending_tables == 0);
        assert!(dispatch.flights.lock().unwrap().is_empty());
        assert!(
            open(1).saved,
            "a new open of the failed page must start a fresh flight"
        );
        assert!(
            open(2).saved,
            "the next page must use the still-running worker"
        );
    }

    #[test]
    fn page_model_reports_an_installed_engine_while_layout_is_still_unknown() {
        let (entered, running) = mpsc::channel();
        let (release, proceed) = mpsc::channel();
        let dispatch = Dispatch::start_with(move |page, flight| {
            if page.number == 1 {
                flight.installed.store(true, Ordering::Release);
                entered.send(()).unwrap();
                let _ = proceed.recv();
            }
            Outcome::default()
        })
        .unwrap();
        dispatch.open(page("local", 1), Instant::now());
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        let active = dispatch.open(page("local", 1), Instant::now());
        assert!(active.checking);
        assert_eq!(active.pending_tables, 0);
        assert!(dispatch.open(page("local", 2), Instant::now()).checking);
        assert!(!dispatch.open(page("other", 3), Instant::now()).checking);
        release.send(()).unwrap();
    }
}
