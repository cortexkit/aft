use super::*;
use crate::data_layer::content::parses_of_for_test;
use crate::data_layer::dead_code_graph::CallGraphFiles as _;
use crate::executor::{install_job_cancellation, JobCancellation};

#[test]
fn cancelled_refresh_and_engine_release_leave_only_encoded_changes() {
    let root = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let checkout = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        store.path(),
        FamilyId::from_digest(Digest128::of(b"retained changed content")),
        root.path(),
    )
    .unwrap();
    let files = 24;
    let paths = (0..files)
        .map(|i| format!("module_{i}.rs").into_bytes())
        .collect::<Vec<_>>();
    for (i, path) in paths.iter().enumerate() {
        std::fs::write(
            root.path().join(std::str::from_utf8(path).unwrap()),
            format!("pub fn before_{i}() {{}}\n"),
        )
        .unwrap();
    }
    checkout.build().unwrap();
    let sources = paths
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let source =
                format!("pub fn target_{i}() {{}}\npub fn caller_{i}() {{ target_{i}(); }}\n");
            std::fs::write(
                root.path().join(std::str::from_utf8(path).unwrap()),
                &source,
            )
            .unwrap();
            source
        })
        .collect::<Vec<_>>();
    checkout.record_paths(&paths).unwrap();
    let runs = || {
        sources
            .iter()
            .map(|source| parses_of_for_test(source.as_bytes()))
            .sum::<usize>()
    };
    let before = runs();

    let token = JobCancellation::new();
    let installed = install_job_cancellation(token.clone());
    let guard = RefreshMemory::simulated(u64::MAX, move |seen, _| {
        // The batch is smaller than the file sampling interval: the first
        // nonzero sample is the boundary after extraction has finished.
        if seen >= files {
            token.request_cancel();
        }
        Some(0)
    });
    assert!(matches!(
        checkout.refresh_callgraph_with(&guard),
        Err(DataError::Cancelled)
    ));
    drop(installed);
    let memory = checkout.memory(&mut aft_store::heap::Seen::new());
    let live = memory.live.unwrap();
    assert_eq!(memory.engine, EngineMemory::NotStarted);
    assert_eq!(
        (
            live.changes,
            live.pending_callgraph_paths,
            live.refreshed_files
        ),
        (files, files, 0)
    );
    assert_eq!(runs(), before + files);
    let encoded = checkout
        .live
        .read()
        .unwrap()
        .changes
        .values()
        .map(|change| {
            let Extracted::Parse(_, record) = change.content.get() else {
                panic!("expected a record for each edit")
            };
            assert!(change.content.source().is_none());
            record.surface.len() + record.body.len()
        })
        .sum::<usize>();
    let parts = checkout.callgraph_memory_parts().unwrap();
    let changes = parts
        .iter()
        .find(|(name, _)| *name == "changes_extracted")
        .unwrap()
        .1;
    assert!(
        changes < encoded + 512 * files,
        "decoded parses are still held: {parts:?}"
    );

    checkout.refresh_callgraph().unwrap().unwrap();
    let file = "module_0.rs";
    let parse = {
        let engine = checkout.engine.lock().unwrap();
        Arc::downgrade(
            &engine
                .as_ref()
                .unwrap()
                .live
                .inputs
                .parses
                .read(file)
                .unwrap()
                .1,
        )
    };
    assert!(parse.upgrade().is_some());
    assert_eq!(
        runs(),
        before + files,
        "retry decoded the record instead of parsing again"
    );
    checkout.clear_engine_for_build();
    assert!(
        parse.upgrade().is_none(),
        "the served graph held a decoded parse"
    );
    let view = checkout.view().unwrap();
    let refreshed = view.dead_code_files();
    assert!(refreshed
        .call_symbols(file)
        .unwrap()
        .symbols
        .iter()
        .any(|symbol| symbol.name == "caller_0"));
    assert!(!refreshed.call_references(file).unwrap().is_empty());
    assert!(refreshed
        .parse(file)
        .unwrap()
        .symbols
        .iter()
        .any(|symbol| symbol.name == "target_0"));

    checkout.refresh_callgraph().unwrap().unwrap();
    assert_eq!(
        runs(),
        before + files,
        "engine restart decoded the record instead of parsing again"
    );
    checkout.publish_changes().unwrap().unwrap();
    let view = checkout.view().unwrap();
    let published = view.dead_code_files();
    assert_eq!(
        refreshed.parse(file).unwrap(),
        published.parse(file).unwrap()
    );
    assert_eq!(
        refreshed.call_references(file).unwrap(),
        published.call_references(file).unwrap()
    );
}
