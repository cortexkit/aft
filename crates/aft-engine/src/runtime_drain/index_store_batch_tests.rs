//! How the watcher drain hands received paths to the index store.

use super::watcher_fixture::watcher_context_with;
use super::*;
use crate::data_layer::checkout::source_work_for_test;

fn indexed_context(root: &Path) -> (AppContext, crossbeam_channel::Sender<WatcherDispatchEvent>) {
    let (ctx, tx) = watcher_context_with(root, AppContext::new);
    ctx.update_config(|config| {
        config.indexes.trigram = true;
        config.indexes.callgraph = false;
    });
    crate::index_test_binding::serve_text_index_for_test(&ctx);
    (ctx, tx)
}

fn indexed(ctx: &AppContext, path: &str) -> bool {
    let checkout = ctx.data_checkout().unwrap();
    let view = checkout.view().unwrap();
    let indexed = view.current_state().get(path.as_bytes()).is_some();
    indexed
}

/// Many small events queue up when files change faster than the drain runs.
/// The clock is frozen, so the slice budget never ends the pass and the scan
/// count depends only on how the drain groups the events.
#[test]
fn a_backlog_of_watcher_events_costs_the_index_store_one_scan() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("seed.rs"), "fn seed() {}\n").unwrap();
    let (ctx, tx) = indexed_context(&root);

    for index in 0..64 {
        let path = root.join(format!("added_{:02}.rs", index % 4));
        std::fs::write(&path, format!("fn added_{index}() {{}}\n")).unwrap();
        tx.send(WatcherDispatchEvent::Paths(vec![path])).unwrap();
    }
    let before = source_work_for_test(&root).scans;
    let _clock = WatcherDrainTestClock::freeze();
    drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);

    assert!(tx.is_empty(), "one pass receives the whole backlog");
    for index in 0..4 {
        assert!(indexed(&ctx, &format!("added_{index:02}.rs")));
    }
    assert_eq!(
        source_work_for_test(&root).scans - before,
        1,
        "64 queued events must share one checkout scan"
    );
}

/// A terminal event ends the pass early. The paths received before it have
/// left the channel, so the index store must still hear about them.
#[test]
fn paths_received_before_a_watcher_failure_still_reach_the_index_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("seed.rs"), "fn seed() {}\n").unwrap();
    let (ctx, tx) = indexed_context(&root);

    let path = root.join("added.rs");
    std::fs::write(&path, "fn added() {}\n").unwrap();
    tx.send(WatcherDispatchEvent::Paths(vec![path])).unwrap();
    tx.send(WatcherDispatchEvent::Error("backend failed".into()))
        .unwrap();
    drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);

    assert!(indexed(&ctx, "added.rs"));
}

/// An ignore file can ignore itself. Then no path event names it, and the
/// index store learns of the change only from the ignore-rules event.
#[test]
fn a_changed_ignore_file_reaches_the_index_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("seed.rs"), "fn seed() {}\n").unwrap();
    std::fs::write(root.join("hidden.rs"), "fn hidden() {}\n").unwrap();
    let (ctx, tx) = indexed_context(&root);
    assert!(indexed(&ctx, "hidden.rs"));

    let ignore = root.join(".ignore");
    std::fs::write(&ignore, "hidden.rs\n.ignore\n").unwrap();
    tx.send(WatcherDispatchEvent::IgnoreRulesChanged {
        paths: vec![ignore],
    })
    .unwrap();
    drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);

    assert!(!indexed(&ctx, "hidden.rs"));
    assert!(indexed(&ctx, "seed.rs"));
}

fn candidates(ctx: &AppContext, text: &str) -> Vec<Vec<u8>> {
    use aft_store::text::{plan_pattern, Scope};

    let checkout = ctx.data_checkout().unwrap();
    let view = checkout.view().unwrap();
    view.text_candidates(&plan_pattern(text, false).unwrap(), Scope::All)
        .unwrap()
}

#[test]
fn reporting_one_hard_link_updates_both_search_candidates() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let first = root.join("a.rs");
    let second = root.join("b.rs");
    std::fs::write(&first, "fn old_name() {}\n").unwrap();
    std::fs::hard_link(&first, &second).unwrap();
    let (ctx, tx) = indexed_context(&root);
    let both = [b"a.rs".to_vec(), b"b.rs".to_vec()];
    assert_eq!(candidates(&ctx, "old_name"), both);

    std::fs::write(&first, "fn new_name() {}\n").unwrap();
    assert_eq!(std::fs::read(&second).unwrap(), b"fn new_name() {}\n");
    tx.send(WatcherDispatchEvent::Paths(vec![first])).unwrap();
    drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);

    assert_eq!(candidates(&ctx, "new_name"), both);
    assert!(candidates(&ctx, "old_name").is_empty());
}

#[cfg(unix)]
#[test]
fn a_watcher_path_keeps_a_literal_backslash() {
    check_watcher_path_bytes(b"dir\\a.rs");
}

// A Mac's file system refuses such a name.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn a_watcher_path_keeps_non_utf8_bytes() {
    check_watcher_path_bytes(b"invalid-\xff.rs");
}

#[cfg(unix)]
fn check_watcher_path_bytes(name: &[u8]) {
    use std::os::unix::ffi::OsStrExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let file = root.join(std::ffi::OsStr::from_bytes(name));
    std::fs::write(&file, "fn old_name() {}\n").unwrap();
    let (ctx, tx) = indexed_context(&root);
    assert_eq!(candidates(&ctx, "old_name"), [name.to_vec()]);

    std::fs::write(&file, "fn new_name() {}\n").unwrap();
    tx.send(WatcherDispatchEvent::Paths(vec![file])).unwrap();
    drain_watcher_events_bounded(&ctx, WATCHER_PATH_DRAIN_BATCH_CAP);

    assert_eq!(candidates(&ctx, "new_name"), [name.to_vec()]);
    assert!(candidates(&ctx, "old_name").is_empty());
}

#[cfg(target_os = "linux")]
mod external_rules;
