//! Foreground-only scan upgrades. A reader can stop waiting without cancelling
//! the page it explicitly opened; no indexing or idle scan calls this module.

mod engine;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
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
    pub offer: Option<String>,
    pub saved: bool,
}

#[derive(Default)]
struct Flight {
    pending: AtomicUsize,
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
    let key = (
        page.cache.clone(),
        page.connection.clone(),
        page.content,
        page.number,
    );
    let session = page.session;
    let flight = {
        let mut flights = dispatch.flights.lock().unwrap();
        if let Some(active) = flights.get(&key) {
            Arc::clone(active)
        } else {
            let flight = Arc::new(Flight::default());
            if dispatch
                .tx
                .try_send((key.clone(), page, Arc::clone(&flight)))
                .is_err()
            {
                return Outcome::default();
            }
            flights.insert(key, Arc::clone(&flight));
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
    let mut outcome = done.clone().unwrap_or_else(|| Outcome {
        pending_tables: flight.pending.load(Ordering::Acquire),
        ..Outcome::default()
    });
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
        let (tx, rx) = mpsc::sync_channel::<(Key, OpenPage, Arc<Flight>)>(QUEUED_PAGES);
        let flights: Arc<Flights> = Arc::default();
        let active = Arc::clone(&flights);
        std::thread::Builder::new()
            .name("scan-page-model".into())
            .spawn(move || {
                let mut engines = HashMap::new();
                while let Ok((key, page, flight)) = rx.recv() {
                    if engines.len() >= MAX_ENGINES && !engines.contains_key(&page.connection) {
                        engines.clear();
                    }
                    let result = get_engine(&mut engines, &page.connection)
                        .map_or_else(Outcome::default, |engine| run(page, &flight, engine));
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
}

fn get_engine<'a>(
    engines: &'a mut HashMap<PathBuf, Engine>,
    path: &Path,
) -> Option<&'a mut Engine> {
    use std::collections::hash_map::Entry;
    Some(match engines.entry(path.to_owned()) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(Engine::new(path)?),
    })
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
    let Some((raster, whole)) = reader
        .model_raster((*page.pdf).clone(), &page.base, page.number, deadline)
        .and_then(|raster| raster.layout(simple.turns))
    else {
        return Outcome::default();
    };
    let mut model = engine.for_page(lane, fingerprint.clone());
    let Ok(layout) = model.blocks(&whole, deadline) else {
        return Outcome::default();
    };
    let size = (whole.width, whole.height);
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
                Ok(None) | Err(Fault::Invalid) => {}
                Err(_) => return Outcome::default(),
            }
        }
        if block.kind == Kind::Table {
            flight.pending.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let rendered = page_model::join(&simple, size, &readings);
    reader.keep_model_page(
        &page.cache,
        page.content,
        page.number,
        SavedPage {
            fingerprint,
            blocks_version: page_model::BLOCKS_VERSION,
            rendered,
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
