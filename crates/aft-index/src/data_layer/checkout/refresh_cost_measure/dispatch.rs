use std::path::PathBuf;
use std::sync::Arc;

use aft_store::ids::{Digest128, FamilyId};

use super::{timed, Checkout, DataLayer, RECORD};

// Invoke each operation in a fresh test process, on a private copy of the
// same starting store. The runner changes the source tree between operations.
#[test]
#[ignore = "requires pinned public checkouts and private store copies"]
fn measure_dispatch_refresh() {
    let path = |name| PathBuf::from(std::env::var_os(name).unwrap());
    let root = path("AFT_REFRESH_ROOT");
    let store = path("AFT_REFRESH_STORE");
    let threads = std::env::var("AFT_REFRESH_THREADS")
        .unwrap()
        .parse()
        .unwrap();
    let operation = std::env::var("AFT_REFRESH_OPERATION").unwrap();
    let layer = Arc::new(DataLayer::new(64 << 20, threads));
    let family = FamilyId::from_digest(Digest128::of(b"refresh dispatch measure"));
    let checkout = Checkout::bind(layer, &store, family, &root).unwrap();

    match operation.as_str() {
        "baseline" | "cold" => {
            let (report, time) = timed(|| checkout.build().unwrap());
            eprintln!(
                "DISPATCH {operation}: {time} parsed={} stored_records={}",
                report.parsed_files, report.stored_records
            );
        }
        "refresh" => {
            let paths = std::fs::read(path("AFT_REFRESH_PATHS")).unwrap();
            let paths = paths.strip_suffix(&[0]).unwrap().split(|&byte| byte == 0);
            let paths = paths.map(<[u8]>::to_vec).collect::<Vec<_>>();
            let (_, record) = timed(|| checkout.record_paths(&paths).unwrap());
            *RECORD.lock().unwrap() = Some(Vec::new());
            let (stats, time) = timed(|| {
                aft_base::alloc_trace::refresh_probe::run(|| {
                    checkout.refresh_callgraph().unwrap().unwrap()
                })
            });
            let (published, publish) =
                timed(|| !stats.cold_build && checkout.publish_changes().unwrap().is_some());
            assert!(published || stats.cold_build);
            let counts = checkout.refresh_counts();
            let (evictions, recomputed) = aft_base::alloc_trace::refresh_probe::memo_counts();
            let admissions = RECORD.lock().unwrap().take().unwrap();
            eprintln!(
                "DISPATCH {operation}: {time} cold_build={} published={published} guard_fallbacks={} evictions={evictions} recomputed={recomputed} record_paths={} record=({record}) publish=({publish}) {}",
                stats.cold_build,
                counts.guard_fallbacks,
                paths.len(),
                admissions.join(" | "),
            );
        }
        _ => panic!("unknown operation {operation}"),
    }
}
