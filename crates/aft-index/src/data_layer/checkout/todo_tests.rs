use super::*;

fn fixture(files: usize) -> (tempfile::TempDir, Checkout, Vec<Vec<u8>>) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    let paths = (0..files)
        .map(|index| {
            let path = format!("file_{index:05}.rs");
            std::fs::write(
                root.join(&path),
                format!("// TODO: marker {index}\npub const VALUE: usize = {index};\n"),
            )
            .unwrap();
            path.into_bytes()
        })
        .collect::<Vec<_>>();
    let checkout = Checkout::bind(
        Arc::new(DataLayer::new(16 << 20, 2)),
        &temp.path().join("store"),
        FamilyId::from_digest(Digest128::of(b"todo-counts")),
        &root,
    )
    .unwrap();
    checkout.build().unwrap();
    (temp, checkout, paths)
}

#[test]
fn todo_count_reads_only_the_changed_file_not_unchanged_records() {
    let (_temp, checkout, paths) = fixture(129);
    let limit = crate::search_index::DEFAULT_MAX_FILE_SIZE;
    checkout
        .todo_counts(&checkout.view().unwrap(), &paths, limit)
        .unwrap();
    std::fs::write(
        checkout.root.join("file_00064.rs"),
        "// FIXME: edited\npub const VALUE: usize = 9000;\n",
    )
    .unwrap();
    checkout.record_paths(&[paths[64].clone()]).unwrap();
    let before = source_work_for_test(checkout.root()).todo_decodes;
    let counts = checkout
        .todo_counts(&checkout.view().unwrap(), &paths, limit)
        .unwrap();
    assert!(
        matches!(&counts[64], PathTodoCounts::Recorded(Some(summary))
        if summary.counts.as_ref().is_some_and(|counts| counts.by_kind == [0, 1, 0, 0, 0]))
    );
    assert_eq!(source_work_for_test(checkout.root()).todo_decodes, before);
    let before = source_work_for_test(checkout.root()).todo_decodes;
    checkout.refresh_callgraph().unwrap();
    checkout.publish_changes().unwrap();
    checkout
        .todo_counts(&checkout.view().unwrap(), &paths, limit)
        .unwrap();
    assert_eq!(
        source_work_for_test(checkout.root()).todo_decodes - before,
        0,
        "publication reuses unchanged record keys, including the edit"
    );
    let before = source_work_for_test(checkout.root()).todo_decodes;
    checkout
        .todo_markers(&checkout.view().unwrap(), &paths, limit)
        .unwrap();
    assert_eq!(
        source_work_for_test(checkout.root()).todo_decodes - before,
        paths.len(),
        "the uncached path used before the memo really decodes every record"
    );
}

#[test]
fn todo_count_leaves_many_worker_edits_pending_without_decoded_parses() {
    let files = 128;
    let (_temp, checkout, paths) = fixture(files);
    checkout.set_only_workers(true);
    checkout.clear_engine_for_build();
    for (index, path) in paths.iter().enumerate() {
        let path = checkout.root.join(std::str::from_utf8(path).unwrap());
        let mut source = format!("// FIXME: worker edit {index}\n");
        for func in 0..64 {
            source.push_str(&format!(
                "pub fn f_{index}_{func}() {{ println!(\"TODO: not a comment\"); }}\n"
            ));
        }
        std::fs::write(path, source).unwrap();
    }
    checkout.record_paths(&paths).unwrap();
    let memory = || checkout.memory(&mut aft_store::heap::Seen::new());
    let before = memory().live.unwrap();
    let starts = checkout.engine_starts();
    let view = checkout.view().unwrap();
    let counts = checkout.todo_counts(&view, &paths, 1 << 20).unwrap();
    assert_eq!(counts.len(), files);
    assert!(counts.iter().all(
        |count| matches!(count, PathTodoCounts::Recorded(Some(summary))
        if summary.counts.as_ref().is_some_and(|counts| counts.by_kind == [0, 1, 0, 0, 0]))
    ));

    let memory = memory();
    let live = memory.live.unwrap();
    assert_eq!(checkout.engine_starts(), starts);
    assert_eq!(memory.engine, EngineMemory::NotStarted);
    assert_eq!(
        (
            live.changes,
            live.pending_callgraph_paths,
            live.refreshed_files
        ),
        (files, files, 0)
    );
    assert!(
        live.callgraph_bytes <= before.callgraph_bytes + 128 * files as u64,
        "TODO count held more than its small summary: before={before:?}, after={live:?}"
    );
    assert!(checkout
        .live
        .read()
        .unwrap()
        .changes
        .values()
        .all(|change| change.content.peek().is_none()));
}

#[test]
fn todo_count_cache_does_not_hide_a_missing_overlay_or_size_limit() {
    let (_temp, checkout, paths) = fixture(2);
    let limit = crate::search_index::DEFAULT_MAX_FILE_SIZE;
    std::fs::write(checkout.root.join("file_00000.rs"), "// BUG: first edit\n").unwrap();
    checkout.record_paths(&[paths[0].clone()]).unwrap();
    let old_view = checkout.view().unwrap();
    checkout.todo_counts(&old_view, &paths, limit).unwrap();
    std::fs::write(
        checkout.root.join("file_00000.rs"),
        "// FIXME: a different edit\n",
    )
    .unwrap();
    checkout.record_paths(&[paths[0].clone()]).unwrap();
    assert!(matches!(
        checkout.todo_counts(&old_view, &paths, limit).unwrap()[0],
        PathTodoCounts::Missing
    ));
    assert!(matches!(
        checkout
            .todo_counts(&checkout.view().unwrap(), &paths, 1)
            .unwrap()[0],
        PathTodoCounts::TooLarge
    ));
    std::fs::remove_file(checkout.root.join("file_00000.rs")).unwrap();
    checkout.record_paths(&[paths[0].clone()]).unwrap();
    assert!(matches!(
        checkout
            .todo_counts(&checkout.view().unwrap(), &paths, limit)
            .unwrap()[0],
        PathTodoCounts::Absent
    ));
}

#[test]
fn todo_count_memo_bounds_entries_and_path_storage() {
    let (_temp, checkout, paths) = fixture(1);
    let view = checkout.view().unwrap();
    let record = view.current_state().get(&paths[0]).unwrap();
    let key = RecordKey::new(record.content, &record.language, EXTRACTOR_VERSION);
    let mut memo = TodoCountMemo::default();
    let insert = |memo: &mut TodoCountMemo, path: &[u8]| {
        memo.insert_all(vec![TodoEntry::new(path.into(), key, None)]);
    };
    let path = |index: usize| {
        let mut path = vec![b'x'; 64];
        path[..std::mem::size_of::<usize>()].copy_from_slice(&index.to_le_bytes());
        path
    };
    // Most of them in one batch, as a checkout's first count adds them.
    let batch = TodoCountMemo::MAX_ENTRIES - 100;
    memo.insert_all(
        (0..batch)
            .map(|index| TodoEntry::new(path(index).into(), key, None))
            .collect(),
    );
    assert_eq!(memo.len(), batch);
    for index in batch..(TodoCountMemo::MAX_ENTRIES + 2) {
        insert(&mut memo, &path(index));
        assert!(memo.len() <= TodoCountMemo::MAX_ENTRIES);
        assert!(memo.path_bytes() <= TodoCountMemo::MAX_PATH_BYTES);
        if index + 1 == TodoCountMemo::MAX_ENTRIES {
            use aft_store::heap::HeapBytes as _;
            assert_eq!(memo.len(), TodoCountMemo::MAX_ENTRIES);
            let bytes = memo.heap_bytes(&mut aft_store::heap::Seen::new());
            assert!(bytes <= 50 * memo.len(), "{bytes} bytes");
        }
    }
    let path = vec![b'x'; TodoCountMemo::MAX_PATH_BYTES];
    insert(&mut memo, &path);
    assert_eq!(memo.len(), 1);
    insert(&mut memo, b"another");
    assert_eq!(memo.path_bytes(), 7);
    insert(&mut memo, &vec![b'x'; TodoCountMemo::MAX_PATH_BYTES + 1]);
    assert_eq!(memo.len(), 1);
}

#[test]
fn todo_counts_read_back_as_they_were_kept() {
    use crate::data_layer::todo_counts::TodoCounts;
    use crate::parser::todo_markers::TodoLanguage;
    let key = |text: &str| RecordKey::from_digest(Digest128::of(text.as_bytes()));
    let marked = TodoCounts {
        total: 3,
        by_kind: [1, 0, 2, 0, 0],
    };
    let language = TodoLanguage::from_name("rust");
    assert!(language.is_some());
    let summaries = [
        None,
        Some(TodoSummary {
            language,
            counts: None,
        }),
        Some(TodoSummary {
            language: None,
            counts: Some(TodoCounts::default()),
        }),
        Some(TodoSummary {
            language,
            counts: Some(marked),
        }),
    ];
    let paths = (0..summaries.len())
        .map(|index| vec![b'a' + index as u8])
        .collect::<Vec<_>>();
    let mut memo = TodoCountMemo::default();
    // Added last to first, the last one twice.
    for index in [3, 2, 1, 0, 3] {
        memo.insert_all(vec![TodoEntry::new(
            paths[index].as_slice().into(),
            key("old"),
            summaries[index].as_ref(),
        )]);
    }
    assert_eq!(memo.len(), 4);
    let same = |found: &Option<PathTodoCounts>, kept: &Option<TodoSummary>| {
        let Some(PathTodoCounts::Recorded(found)) = found else {
            return false;
        };
        let fields = |summary: &Option<TodoSummary>| {
            summary
                .as_ref()
                .map(|summary| (summary.language, summary.counts.clone()))
        };
        fields(found) == fields(kept)
    };
    for order in [[0, 1, 2, 3], [3, 1, 0, 2]] {
        let asked = order.map(|index| paths[index].clone());
        let found = memo.get_all(&asked, &[Some(key("old")); 4]);
        for (found, index) in found.iter().zip(order) {
            assert!(same(found, &summaries[index]), "{found:?}");
        }
    }
    let found = memo.get_all(
        &[paths[0].clone(), paths[1].clone(), b"unknown".to_vec()],
        &[Some(key("new")), None, Some(key("old"))],
    );
    assert!(found.iter().all(Option::is_none), "{found:?}");
}
