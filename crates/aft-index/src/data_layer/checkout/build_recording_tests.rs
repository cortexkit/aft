use super::composed_checks::{callers_of, candidates_for, family, write};
use super::*;
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn a_coalesced_save_and_undo_is_checked_against_the_builds_scan() {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    let path = "src/lib.rs";
    let original = "mod util; pub fn original_entry() { util::callee(); }\n";
    write(root.path(), "Cargo.toml", "[package]\nname = \"demo\"\n");
    write(root.path(), path, original);
    write(root.path(), "src/util.rs", "pub fn callee() {}\n");
    let checkout =
        Arc::new(Checkout::bind(Arc::clone(&layer), store.path(), family(), root.path()).unwrap());
    let start = hold_call_graph_for_test(root.path());
    let publish = hold_build_publication_for_test(root.path());
    let worker = Arc::clone(&checkout);
    let build = std::thread::spawn(move || worker.build());
    let deadline = Instant::now() + Duration::from_secs(30);
    while checkout.status().text != PlaneStatus::Ready {
        assert!(
            Instant::now() < deadline,
            "the first text view did not arrive"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    write(root.path(), path, "mod util; pub fn temporary_name() {}\n");
    drop(start);
    publish.wait_until_held();
    write(root.path(), path, original);
    // Both watcher events name one file. By the time the drain sees it, its
    // bytes match the text view, but not the incoming build's scan.
    checkout.record_paths(&[path.as_bytes().to_vec()]).unwrap();
    assert_eq!(
        candidates_for(&checkout.view().unwrap(), "original_entry"),
        [path]
    );
    drop(publish);
    build.join().unwrap().unwrap();

    let view = checkout.view().unwrap();
    assert_eq!(candidates_for(&view, "original_entry"), [path]);
    assert!(candidates_for(&view, "temporary_name").is_empty());
    if view.status().callgraph != PlaneStatus::Ready {
        checkout.refresh_callgraph().unwrap();
    }
    assert_eq!(checkout.status().callgraph, PlaneStatus::Ready);
    let actual = callers_of(&checkout.view().unwrap(), "src/util.rs", "callee");
    let control = tempfile::tempdir().unwrap();
    let cold = Checkout::bind(layer, control.path(), family(), root.path()).unwrap();
    cold.build().unwrap();
    let expected = callers_of(&cold.view().unwrap(), "src/util.rs", "callee");
    assert!(expected.contains("original_entry"), "{expected}");
    assert_eq!(actual, expected);
}

type OpenGate = (mpsc::Sender<()>, mpsc::Receiver<()>);
static HELD_OPENS: Mutex<BTreeMap<PathBuf, OpenGate>> = Mutex::new(BTreeMap::new());

fn hold_open(path: PathBuf) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, observed) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    HELD_OPENS.lock().unwrap().insert(path, (entered, resume));
    (observed, release)
}

fn pause_open(path: &Path, file: &std::fs::File) -> std::io::Result<()> {
    aft_base::call_places::check_member(path, file)?;
    let gate = HELD_OPENS.lock().unwrap().remove(path);
    if let Some((entered, release)) = gate {
        entered.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(30)).unwrap();
    }
    Ok(())
}

#[test]
fn the_first_text_view_includes_already_reported_files() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let store = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(8 << 20, 2).checking_opened(pause_open));
    write(&root, "seed.txt", "seed\n");
    let checkout = Arc::new(Checkout::bind(layer, store.path(), family(), &root).unwrap());
    let (seed_open, read_seed) = hold_open(root.join("seed.txt"));
    let (late_open, read_late) = hold_open(root.join("extra.txt"));
    let worker = Arc::clone(&checkout);
    let build = std::thread::spawn(move || worker.build());
    seed_open.recv_timeout(Duration::from_secs(30)).unwrap();
    let writer = checkout.writer().unwrap();
    let at_writer = publication_tests::watch_writer_wait(&root);
    read_seed.send(()).unwrap();
    at_writer.wait();

    write(&root, "extra.txt", "late_marker\n");
    checkout.record_paths(&[b"extra.txt".to_vec()]).unwrap();
    assert!(checkout.view().is_none());
    drop(writer);
    late_open.recv_timeout(Duration::from_secs(30)).unwrap();
    let (during, view) = checkout.status_view();
    read_late.send(()).unwrap();
    build.join().unwrap().unwrap();

    assert_eq!(
        candidates_for(&checkout.view().unwrap(), "late_marker"),
        ["extra.txt"]
    );
    assert_ne!(
        during.text,
        PlaneStatus::Ready,
        "ready before reading the reported file"
    );
    assert!(
        view.is_none(),
        "the first view became visible before the replay"
    );
}

#[test]
fn a_publication_reports_pending_after_two_overfull_comparisons() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let store = tempfile::tempdir().unwrap();
    let layer = Arc::new(DataLayer::new(8 << 20, 2).checking_opened(pause_open));
    write(&root, "seed.txt", "seed\n");
    let checkout = Arc::new(Checkout::bind(layer, store.path(), family(), &root).unwrap());
    let (seed_open, read_seed) = hold_open(root.join("seed.txt"));
    let worker = Arc::clone(&checkout);
    let build = std::thread::spawn(move || worker.publish_text_first());
    seed_open.recv_timeout(Duration::from_secs(30)).unwrap();
    let writer = checkout.writer().unwrap();
    let at_writer = publication_tests::watch_writer_wait(&root);
    read_seed.send(()).unwrap();
    at_writer.wait();

    // The overflow forces a whole comparison, including the file not
    // named in this report batch. Block each comparison at its read.
    let paths = (0..=recording::BUILD_REPORT_LIMIT)
        .map(|n| format!("deleted-{n}.txt").into_bytes())
        .collect::<Vec<_>>();
    write(&root, "whole.txt", "whole_marker\n");
    let whole = root.join("whole.txt");
    let (first, resume_first) = hold_open(whole.clone());
    checkout.record_paths(&paths).unwrap();
    drop(writer);
    first.recv_timeout(Duration::from_secs(30)).unwrap();
    checkout.record_paths(&paths).unwrap();
    let (second, resume_second) = hold_open(whole);
    resume_first.send(()).unwrap();
    second.recv_timeout(Duration::from_secs(30)).unwrap();
    checkout.record_paths(&paths).unwrap();
    assert!(checkout.view().is_none());
    let (request, requested) = mpsc::channel();
    checkout.set_build_comparison(Arc::new(move || request.send(()).unwrap()));
    resume_second.send(()).unwrap();

    assert!(build.join().unwrap().unwrap());
    requested.recv_timeout(Duration::from_secs(30)).unwrap();
    let view = checkout.view().unwrap();
    assert!(view.status().uncompared);
    assert_ne!(view.status().text, PlaneStatus::Ready);
    assert_eq!(candidates_for(&view, "whole_marker"), ["whole.txt"]);
}
