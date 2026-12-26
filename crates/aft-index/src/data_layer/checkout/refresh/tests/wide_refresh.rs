//! A refresh that reaches more files than are always admitted, in a checkout
//! large enough that it is still cheaper than a cold build.

use super::*;
use crate::data_layer::checkout::composed_checks::callers_of;
use crate::data_layer::checkout_gate::compare_engines;
use crate::executor::{install_job_cancellation, JobCancellation};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(60);
/// More than the 1,024 files a refresh may always work on.
const CALLERS: usize = 1_100;

/// A built checkout of [`CALLERS`] files calling `get` on a value of unknown
/// type and `others` files that call no method, with one recorded edit: an
/// interface declaring `get`, which any of those values may be, so it reaches
/// every caller.
fn edited(others: usize) -> (tempfile::TempDir, tempfile::TempDir, Checkout) {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let write = |path: &str, text: String| std::fs::write(root.path().join(path), text).unwrap();
    write(
        "store.ts",
        "export class Store { get(): number { return 1; } }\n".into(),
    );
    for i in 0..CALLERS {
        write(
            &format!("c{i}.ts"),
            format!("export function c{i}(x) {{ return x.get(); }}\n"),
        );
    }
    for i in 0..others {
        write(&format!("o{i}.ts"), format!("export const o{i} = {i};\n"));
    }
    let checkout = bind(root.path(), store.path());
    checkout.build().unwrap();
    write(
        "extra.ts",
        "export interface Extra { get(): number }\n".into(),
    );
    checkout.record_paths(&[b"extra.ts".to_vec()]).unwrap();
    (root, store, checkout)
}

fn bind(root: &Path, store: &Path) -> Checkout {
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let family = FamilyId::from_digest(Digest128::of(b"wide refresh"));
    Checkout::bind(layer, store, family, root).unwrap()
}

fn assert_matches_cold(checkout: &Checkout, root: &Path, files: usize) {
    let store = tempfile::tempdir().unwrap();
    let cold = bind(root, store.path());
    cold.build().unwrap();
    assert_eq!(compare_engines(checkout, &cold).unwrap().files, files);
}

/// The same edit, reaching the same files: refreshed in place where they are
/// two thirds of the checkout at most, rebuilt cold where they are more.
#[test]
fn a_fan_out_past_1024_files_is_refreshed_in_place_only_in_a_large_enough_checkout() {
    for (others, in_place) in [(700, true), (400, false)] {
        let (root, _store, checkout) = edited(others);
        let stats = checkout.refresh_callgraph().unwrap().unwrap();
        assert_eq!(!stats.cold_build, in_place, "{others}: {stats:?}");
        assert_eq!(
            checkout.refresh_counts(),
            RefreshCounts {
                refreshes: u64::from(in_place),
                precheck_fallbacks: u64::from(!in_place),
                ..Default::default()
            }
        );
        if in_place {
            assert_eq!(stats.sites_resolved, CALLERS + 1);
        }
        assert_matches_cold(&checkout, root.path(), CALLERS + others + 2);
    }
}

/// What the earlier passes resolved waits encoded while the call sites are
/// resolved, the part of a refresh that needs the most memory.
#[test]
fn nothing_resolved_earlier_is_held_decoded_while_call_sites_are_resolved() {
    let (root, _store, checkout) = edited(2_600);
    let changed = (0..20).map(|i| format!("o{i}.ts")).collect::<Vec<_>>();
    for path in &changed {
        std::fs::write(root.path().join(path), "export function moved() {}\n").unwrap();
    }
    let paths = changed.iter().map(|path| path.clone().into_bytes());
    checkout.record_paths(&paths.collect::<Vec<_>>()).unwrap();
    let stats = checkout.refresh_callgraph().unwrap().unwrap();
    assert!(!stats.cold_build);
    assert_eq!((stats.resolved, stats.sites_resolved), (21, CALLERS + 21));
    assert_eq!(stats.decoded_before_sites, 0);
    assert_matches_cold(&checkout, root.path(), CALLERS + 2_602);
}

/// While a wide refresh is working, readers get the published graph without
/// waiting for it, and a cancelled one stops, keeping its edit pending and
/// the published graph as it was.
#[test]
fn a_wide_refresh_leaves_readers_alone_and_stops_when_cancelled() {
    let (root, _store, checkout) = edited(2_300);
    let token = JobCancellation::new();
    let (entered, working) = mpsc::channel();
    let (release, proceed) = mpsc::channel::<()>();
    let proceed = std::sync::Mutex::new(proceed);
    std::thread::scope(|scope| {
        let refresh = scope.spawn(|| {
            let _token = install_job_cancellation(token.clone());
            let held = AtomicBool::new(false);
            // Holds the refresh at a check part way through the call sites.
            let guard = RefreshMemory::simulated(1, move |_, sites| {
                if sites >= 512 && !held.swap(true, Relaxed) {
                    entered.send(()).unwrap();
                    let _ = proceed.lock().unwrap().recv();
                }
                Some(0)
            });
            checkout.refresh_callgraph_with(&guard)
        });
        working.recv_timeout(DEADLINE).unwrap();
        assert!(
            checkout.engine.try_lock().is_err(),
            "the refresh is not working"
        );

        let (answered, answer) = mpsc::channel();
        let checkout = &checkout;
        scope.spawn(move || {
            let view = checkout.view().unwrap();
            let pending = view.status().callgraph_pending;
            answered
                .send((pending, callers_of(&view, "store.ts", "Store::get")))
                .unwrap();
        });
        let answer = answer.recv_timeout(DEADLINE);
        token.request_cancel();
        drop(release);
        let (pending, callers) = answer.expect("a reader waited for the refresh");
        assert_eq!(pending, 1);
        assert!(!callers.is_empty());
        let result = refresh.join().unwrap();
        assert!(matches!(result, Err(DataError::Cancelled)), "{result:?}");
    });
    assert!(checkout.engine.lock().unwrap().is_none());
    assert_eq!(checkout.status().callgraph_pending, 1);
    assert_eq!(checkout.refresh_counts(), RefreshCounts::default());

    let stats = checkout.refresh_callgraph().unwrap().unwrap();
    assert!(!stats.cold_build, "{stats:?}");
    assert_matches_cold(&checkout, root.path(), CALLERS + 2_302);
}

/// Each file whose sites are resolved again is decoded once, for its inputs,
/// its new fragment and its slice.
#[test]
fn a_refresh_decodes_each_file_whose_sites_it_resolves_once() {
    use crate::data_layer::callgraph::decode_counts::{self, COUNTED};

    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let write = |path: &str, text: String| std::fs::write(root.path().join(path), text).unwrap();
    std::fs::create_dir(root.path().join(COUNTED)).unwrap();
    let callers = 100;
    let mut expected = BTreeMap::new();
    for i in 0..callers {
        let path = format!("{COUNTED}c{i}.ts");
        write(
            &path,
            format!("export function c{i}(x) {{ return x.get(); }}\n"),
        );
        expected.insert(path, (1, 1));
    }
    let checkout = bind(root.path(), store.path());
    checkout.build().unwrap();
    write(
        "extra.ts",
        "export interface Extra { get(): number }\n".into(),
    );
    checkout.record_paths(&[b"extra.ts".to_vec()]).unwrap();
    checkout.drop_engine_for_test();
    decode_counts::take();
    let stats = checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(stats.sites_resolved, callers + 1);
    assert_eq!(decode_counts::take(), expected);
    assert_matches_cold(&checkout, root.path(), callers + 1);
}
