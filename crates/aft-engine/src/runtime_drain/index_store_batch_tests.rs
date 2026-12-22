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
