use super::*;
use aft_documents::{DocumentReader, Limits};
use aft_store::ContentKey;
use std::path::Path;

#[cfg(windows)]
#[test]
fn document_fill_waits_for_the_last_foreground_search() {
    let mut foreground = Foreground::default();
    let start = Instant::now();
    foreground.enter();
    foreground.enter();
    assert!(foreground.paused(start));
    assert!(!foreground.leave(start));
    assert!(foreground.paused(start + Duration::from_secs(2)));
    assert_eq!(foreground.completed, 0);
    let end = start + Duration::from_secs(2);
    assert!(foreground.leave(end));
    assert_eq!(foreground.completed, 1);
    assert!(foreground.paused(end + Duration::from_millis(999)));
    assert!(!foreground.paused(end + Duration::from_secs(1)));
}

#[cfg(windows)]
#[test]
fn document_fill_adopts_the_foregrounds_saved_text_only_for_an_unchanged_source() {
    use crate::document_list::DocumentIdentity;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let cache = temp.path().join("cache");
    std::fs::create_dir(&root).unwrap();
    let relative = Path::new("saved.eml");
    let path = root.join(relative);
    let bytes = b"Subject: stable\n\nNative words\n";
    std::fs::write(&path, bytes).unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_600_000_000, 0)).unwrap();
    let text = aft_documents::read(Format::Email, bytes, &Limits::default()).unwrap();
    let mut list = DocumentList::default();
    list.insert(
        relative.to_path_buf(),
        NativeStat::read(&path).unwrap(),
        DocumentIdentity::from_native_text(ContentKey::of(bytes), &text),
    );
    list.publish(&cache, &root).unwrap();
    let start = Instant::now();
    let mut round = Round {
        remaining: VecDeque::new(),
        list: DocumentList::default(),
        checkpoint: Checkpoint::new(start),
        started: start,
        total: 1,
        cloud: 0,
        excess: 0,
        scans: VecDeque::new(),
        foreground_completed: 1,
        foreground_saved: DocumentSnapshot::load(&cache, &root),
    };
    assert!(round.has_saved_text(&path, relative));
    assert_eq!(round.checkpoint.pending, 1);
    assert!(has_saved_text(
        &round.list,
        relative,
        &NativeStat::read(&path).unwrap()
    ));
    std::fs::write(&path, b"Subject: changed\n\nother words").unwrap();
    assert!(!round.has_saved_text(&path, relative));
    assert_eq!(round.checkpoint.pending, 1);
}

#[test]
fn document_fill_does_not_hold_state_while_writing_the_list() {
    let fill = Fill::default();
    let state = fill.state.lock();
    let (state, ()) = fill.publish_outside_state(state, || {
        // The watcher must be able to record an edit while publication is
        // staging bytes, even on a volume whose writes have stalled.
        fill.state
            .try_lock()
            .expect("watcher could not lock state")
            .dirty = true;
    });
    assert!(state.dirty);
}

#[test]
fn a_stalled_document_list_does_not_hold_up_the_end_of_aft() {
    let (stalled, never) = std::sync::mpsc::channel::<()>();
    let (saved, finished) = std::sync::mpsc::channel::<()>();
    drop(saved);
    // Two projects on a stalled volume share one wait.
    let (also_stalled, never_either) = std::sync::mpsc::channel::<()>();
    let started = Instant::now();
    DataCheckout::wait_for_document_lists(vec![never, finished, never_either]);
    assert!(started.elapsed() >= EXIT_WAIT);
    drop((stalled, also_stalled));
}

#[test]
fn document_fill_checkpoint_uses_entry_growth_or_elapsed_time() {
    let start = Instant::now();
    let mut checkpoint = Checkpoint::new(start);
    assert!(!checkpoint.due(32_000, start + Duration::from_secs(60), true));
    checkpoint.pending = 255;
    assert!(!checkpoint.due(100, start, false));
    checkpoint.pending = 256;
    assert!(checkpoint.due(100, start, false));
    assert!(!checkpoint.due(32_000, start + Duration::from_secs(59), false));
    assert!(checkpoint.due(32_000, start + Duration::from_secs(60), false));
    assert!(checkpoint.due(32_000, start, true));
    checkpoint.pending = 3999;
    assert!(!checkpoint.due(32_000, start, false));
    checkpoint.pending = 4000;
    assert!(checkpoint.due(32_000, start, false));
}

#[test]
fn document_fill_restart_recovers_the_unwritten_paths_without_rereading_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("library");
    let cache = dir.path().join("cache");
    std::fs::create_dir(&root).unwrap();
    let files = ["saved.eml", "unwritten.eml", "unvisited.eml"];
    for (i, name) in files.iter().enumerate() {
        let path = root.join(name);
        let input = format!("From: test@example.invalid\nSubject: Record {i}\n\ncommon marker {i}");
        std::fs::write(&path, input.as_bytes()).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_600_000_000, 0))
            .unwrap();
        // Supply real extracted text without starting an external reader. A
        // cache hit still requires the source read when its stamp was lost.
        let text =
            aft_documents::read(Format::Email, input.as_bytes(), &Limits::default()).unwrap();
        DocumentReader::global().keep(&cache, ContentKey::of(input.as_bytes()), text);
    }
    let mut source_reads = Vec::new();
    let mut fill_file = |list: &mut DocumentList, name: &str| {
        let relative = Path::new(name);
        let path = root.join(relative);
        if NativeStat::read(&path).is_ok_and(|stamp| has_saved_text(list, relative, &stamp)) {
            return;
        }
        source_reads.push(name.to_owned());
        let deadline = Instant::now() + Duration::from_secs(5);
        let opened = source::OpenDocument::open_search(&path, deadline).unwrap();
        let stamp = opened.stamp.clone().unwrap();
        let identity = opened
            .prepare(&path, &cache, deadline)
            .unwrap()
            .extract(&cache, deadline)
            .unwrap();
        list.insert(relative.to_owned(), stamp, identity);
    };

    let start = Instant::now();
    let mut checkpoint = Checkpoint::new(start);
    let mut list = DocumentList::default();
    fill_file(&mut list, files[0]);
    checkpoint.pending += 1;
    let first = start + Duration::from_secs(60);
    assert!(checkpoint.due(list.len(), first, false));
    checkpoint.write(&list, Publication::reserve(&cache, &root), first);
    fill_file(&mut list, files[1]);
    checkpoint.pending += 1;
    assert!(!checkpoint.due(list.len(), first + Duration::from_secs(1), false));
    drop(list); // No clean close: the second stamp never reached disk.

    let mut restored = DocumentList::load(&cache, &root);
    for (i, name) in files.iter().enumerate() {
        fill_file(&mut restored, name);
        let path = Path::new(name);
        let stamp = NativeStat::read(&root.join(path)).unwrap();
        let identity = restored.known(path, &stamp).unwrap();
        let Some(source::Outcome::Text(text)) = source::known(&cache, identity, false) else {
            panic!("the restarted fill did not find {name}");
        };
        assert!(text.text.contains(&format!("common marker {i}")));
    }
    assert_eq!(source_reads, [files[0], files[1], files[1], files[2]]);
}
