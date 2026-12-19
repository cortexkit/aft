//! Instrumentation for the ignored Linux cold slice-sink measurement.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Instant;

use super::{timed, Checkout, DataLayer};
use crate::test_allocations::{count, profile::cpu_ns, snapshot};
use aft_store::ids::{Digest128, FamilyId};

static PROFILE: AtomicBool = AtomicBool::new(false);
static SINK_NS: AtomicU64 = AtomicU64::new(0);
static INSERT_NS: AtomicU64 = AtomicU64::new(0);
static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static STAGES: Mutex<Vec<(&str, f64)>> = Mutex::new(Vec::new());

macro_rules! parts {
    ($($name:ident),+ $(,)?) => {
        $(pub(in crate::data_layer) static $name: Part = Part::new();)+
        static PARTS: &[(&str, &Part)] = &[$((stringify!($name), &$name)),+];
    };
}

parts!(
    PARSE_READ,
    SLICE_BUILD,
    SLICE_TERMS,
    INPUT_TERMS,
    METHOD_TERMS,
    FRAGMENT_ENCODE,
    FRAGMENT_KEY,
    SLICE_ENCODE,
    PACK,
    SPILL_LOCK,
    SPILL_ADD,
);

pub(in crate::data_layer) struct Part {
    wall: AtomicU64,
    cpu: AtomicU64,
    allocations: AtomicUsize,
    bytes: AtomicUsize,
}

impl Part {
    const fn new() -> Self {
        Self {
            wall: AtomicU64::new(0),
            cpu: AtomicU64::new(0),
            allocations: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
        }
    }
}

pub(in crate::data_layer) fn span<T>(part: &Part, run: impl FnOnce() -> T) -> T {
    if !PROFILE.load(Relaxed) {
        return run();
    }
    let wall = Instant::now();
    let cpu = cpu_ns();
    let (allocations, bytes) = snapshot();
    let result = run();
    let (end_allocations, end_bytes) = snapshot();
    part.cpu.fetch_add(cpu_ns() - cpu, Relaxed);
    part.wall
        .fetch_add(wall.elapsed().as_nanos() as u64, Relaxed);
    part.allocations
        .fetch_add(end_allocations - allocations, Relaxed);
    part.bytes.fetch_add(end_bytes - bytes, Relaxed);
    result
}

pub(in crate::data_layer) fn worker<T>(run: impl FnOnce() -> T) -> T {
    if PROFILE.load(Relaxed) {
        count(run).0
    } else {
        run()
    }
}

pub(in crate::data_layer) fn sink<T>(run: impl FnOnce() -> T) -> T {
    wall(&SINK_NS, run)
}

pub(in crate::data_layer) fn insert<T>(run: impl FnOnce() -> T) -> T {
    wall(&INSERT_NS, run)
}

fn wall<T>(total: &AtomicU64, run: impl FnOnce() -> T) -> T {
    let start = ORIGIN.get().map(|_| Instant::now());
    let result = run();
    if let Some(start) = start {
        total.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
    }
    result
}

#[test]
#[ignore = "release-mode cold slice profile over pinned public fixtures"]
fn measure_cold_slice() {
    let env = |name| std::env::var_os(name).unwrap_or_else(|| panic!("missing {name}"));
    let root = PathBuf::from(env("AFT_TEST_SLICE_ROOT"));
    let store = PathBuf::from(env("AFT_TEST_SLICE_STORE"));
    let threads = env("AFT_TEST_SLICE_THREADS")
        .into_string()
        .unwrap()
        .parse()
        .unwrap();
    let checkout = Checkout::bind(
        std::sync::Arc::new(DataLayer::new(64 << 20, threads)),
        &store,
        FamilyId::from_digest(Digest128::of(b"cold slice measurement")),
        &root,
    )
    .unwrap();
    let prepare = std::env::var_os("AFT_TEST_SLICE_PREPARE").is_some();
    let profile = std::env::var_os("AFT_TEST_SLICE_PROFILE").is_some();
    assert_eq!(
        checkout.needs_build(),
        prepare,
        "expected a saved publication for the timed build"
    );
    if !prepare {
        crate::data_layer::refresh_probe::set_observer(|name| {
            let ms = ORIGIN.get().unwrap().elapsed().as_secs_f64() * 1_000.0;
            STAGES.lock().unwrap().push((name, ms));
        });
        ORIGIN.set(Instant::now()).unwrap();
        PROFILE.store(profile, Relaxed);
    }
    let (report, timing) = timed(|| checkout.build().unwrap());
    PROFILE.store(false, Relaxed);
    assert!(!report.superseded);
    assert!(report.parsed_files > 0);
    assert!(!report.resumed_passes);
    if !prepare {
        assert!(
            report.stored_records > 0,
            "cold build did not reuse stored parse records"
        );
        assert!(SINK_NS.load(Relaxed) > 0);
    }
    eprintln!(
        "COLD {timing} files={} parsed={} reused={} scan_ms={:.3} resolve_ms={:.3} write_ms={:.3} publish_ms={:.3} sink_ms={:.3} serial_insert_ms={:.3}",
        report.files, report.parsed_files, report.stored_records, report.scan_ms,
        report.resolve_ms, report.write_ms, report.publish_ms,
        SINK_NS.load(Relaxed) as f64 / 1e6, INSERT_NS.load(Relaxed) as f64 / 1e6,
    );
    for (stage, ms) in STAGES.lock().unwrap().iter() {
        eprintln!("STAGE {stage} elapsed_ms={ms:.3}");
    }
    if profile {
        for (name, part) in PARTS {
            eprintln!(
                "SLICE {name} cpu_ms={:.3} worker_ms={:.3} allocations={} bytes={}",
                part.cpu.load(Relaxed) as f64 / 1e6,
                part.wall.load(Relaxed) as f64 / 1e6,
                part.allocations.load(Relaxed),
                part.bytes.load(Relaxed),
            );
        }
    }
    if let Some(out) = std::env::var_os("AFT_TEST_SLICE_EXPORT") {
        let reference = std::env::var_os("AFT_TEST_SLICE_REFERENCE").map(PathBuf::from);
        let count =
            super::super::exactness::export(&checkout, &PathBuf::from(out), reference.as_deref())
                .expect("raw exactness export");
        eprintln!("EXACTNESS exported {count} full FileResolutions; StoredSlices::failures()=[]");
    }
}
