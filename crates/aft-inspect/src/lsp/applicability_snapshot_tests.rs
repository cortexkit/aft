use super::*;
use crate::lsp::applicability_snapshot::is_test_tree;
use crate::lsp::manager::{walk_inspect_area, LspManager};

fn copy_tree(source: &Path, target: &Path) {
    std::fs::create_dir(target).unwrap();
    for entry in source.read_dir().unwrap() {
        let entry = entry.unwrap();
        let target = target.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn compact_applicability_snapshot_matches_legacy_indexes_for_real_fixture() {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let root = parent.join("rust_bin_targets");
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo package directory");
    copy_tree(
        &Path::new(&manifest_dir).join("../aft/tests/fixtures/callgraph/rust_bin_targets"),
        &root,
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"nonutf8-\xff.rs");
        if let Err(error) = std::fs::write(root.join("src").join(name), "fn f() {}\n") {
            // Some filesystems reject non-UTF-8 names. Keep the rest of the fixture.
            assert_eq!(error.raw_os_error(), Some(libc::EILSEQ), "{error}");
        }
    }
    let external = parent.join(".gitignore");
    std::fs::write(&external, "# external dependency\n").unwrap();
    let config = Config {
        project_root: Some(root.clone()),
        ..Config::default()
    };
    let capture = Capture::start(&root);
    observe_ancestor_ignores(&root);
    // Test-inclusive walks bypass the shared cache, leaving the legacy file map.
    let mut walk = walk_inspect_area(
        &root,
        None,
        &config,
        Instant::now() + Duration::from_secs(10),
        true,
        &[],
    )
    .unwrap();
    let (mut watch, _) = capture.finish();
    watch.directories = input_directories(&root, &watch.inputs);
    let files = walk.files_for_compaction();
    let compact = Arc::new(CompactSnapshot::new(&root, &watch, &files));

    assert!(files.len() > 5);
    assert!(watch.dependencies.contains_key(&external));
    assert!(watch.inputs.contains(&external));
    assert!(!watch.directories.is_empty());
    assert!(!watch.identities.is_empty());
    assert_eq!(compact.unpack_files(), *files);
    let round_trip = compact.unpack_watch_inputs();
    assert_eq!(round_trip.dependencies, watch.dependencies);
    assert_eq!(round_trip.inputs, watch.inputs);
    assert_eq!(round_trip.directories, watch.directories);
    assert_eq!(round_trip.identities, watch.identities);

    let nonexistent = root.join("no-such-file");
    for path in watch
        .inputs
        .iter()
        .chain(&watch.directories)
        .chain(files.keys())
        .chain([&root, &parent, &nonexistent])
    {
        assert_eq!(
            compact.contains_input(path),
            watch.inputs.contains(path),
            "{path:?}"
        );
        assert_eq!(
            compact.contains_directory(path),
            watch.directories.contains(path),
            "{path:?}"
        );
        assert_eq!(
            compact.contains_file(path),
            files.contains_key(path),
            "{path:?}"
        );
    }
    for identity in watch
        .identities
        .iter()
        .copied()
        .chain([(0, 0), (u64::MAX, u64::MAX)])
    {
        assert_eq!(
            compact.contains_identity(&identity),
            watch.identities.contains(&identity)
        );
    }
    let mut expected_examples = HashMap::new();
    for (path, producers) in &*files {
        if !is_test_tree(&root, path) {
            for producer in producers {
                expected_examples
                    .entry(producer.clone())
                    .or_insert_with(|| path.clone());
            }
        }
    }
    assert_eq!(compact.source_examples(), expected_examples);
    assert!(unchanged(compact.dependencies()));
    std::fs::write(&external, "longer than the old external dependency\n").unwrap();
    assert_eq!(
        unchanged(compact.dependencies()),
        unchanged(&watch.dependencies)
    );
    assert!(!unchanged(compact.dependencies()));

    drop(files);
    let manager = LspManager::new();
    let legacy = manager.classify_applicable_servers(walk.clone(), &config);
    walk.use_compact_index(compact);
    let packed = manager.classify_applicable_servers(walk, &config);
    assert_eq!(legacy.server_keys, packed.server_keys);
    assert_eq!(legacy.inspect_file_counts(), packed.inspect_file_counts());
}

fn assert_invalidation_wait_leaves_other_roots_available(batch: bool) {
    let temp = tempfile::tempdir().unwrap();
    let parent = crate::path_identity::canonicalize_normalized(temp.path());
    let blocked_root = parent.join("blocked");
    let other_root = parent.join("other");
    let cache = ApplicabilityCache::default();
    let config = Config::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    for root in [&blocked_root, &other_root] {
        std::fs::create_dir(root).unwrap();
        cache
            .walk(root, &config, deadline, || {
                walk_inspect_area(root, None, &config, deadline, true, &[])
            })
            .unwrap();
    }
    let flight = Arc::clone(
        &cache.entries.lock()[&(blocked_root.clone(), Arc::new(DiscoveryKey::new(&config)))],
    );

    std::thread::scope(|scope| {
        let state = flight.state.lock();
        let invalidation = scope.spawn(|| {
            if batch {
                cache.invalidate_batch(&blocked_root, &[blocked_root.join("missing.txt")], false);
            } else {
                cache.invalidate(&blocked_root, InvalidationCause::CreateRemoveRename);
            }
        });
        // A waiter either takes a flight reference or locks the entries map
        // before waiting for state. Don't race the unrelated lookup against it.
        let wait_until = Instant::now() + Duration::from_secs(5);
        while !cache.entries.is_locked() && Arc::strong_count(&flight) == 2 {
            assert!(Instant::now() < wait_until, "invalidation did not start");
            std::thread::sleep(Duration::from_millis(1));
        }

        let (sent, received) = std::sync::mpsc::channel();
        let (cache, other_root, config) = (&cache, &other_root, &config);
        let lookup = scope.spawn(move || {
            let result = cache.walk(other_root, config, deadline, || {
                panic!("the unrelated root should stay warm")
            });
            sent.send(result).unwrap();
        });
        let result = received.recv_timeout(Duration::from_secs(5));
        drop(state);
        invalidation.join().unwrap();
        lookup.join().unwrap();
        result
            .expect("an unrelated lookup must finish before the blocked flight is released")
            .unwrap();
    });
}

#[test]
fn applicability_invalidation_wait_leaves_other_roots_available() {
    assert_invalidation_wait_leaves_other_roots_available(false);
}

#[test]
fn applicability_invalidation_wait_leaves_other_roots_available_for_batches() {
    assert_invalidation_wait_leaves_other_roots_available(true);
}

#[test]
fn applicability_topology_publish_rechecks_the_captured_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::path_identity::canonicalize_normalized(temp.path());
    let cache = ApplicabilityCache::default();
    let config = Config::default();
    let deadline = Instant::now() + Duration::from_secs(30);
    cache
        .walk(&root, &config, deadline, || {
            walk_inspect_area(&root, None, &config, deadline, true, &[])
        })
        .unwrap();
    let flight =
        Arc::clone(&cache.entries.lock()[&(root.clone(), Arc::new(DiscoveryKey::new(&config)))]);
    let basis = TopologyBasis::capture(&flight, &root, &flight.state.lock()).unwrap();
    let publish_from_basis = |name| {
        let paths = [root.join(name)];
        cache.absorb_topology_batch(&paths, &paths, std::slice::from_ref(&basis))
    };

    assert!(publish_from_basis("first-removed.txt"));
    assert!(
        !publish_from_basis("second-removed.txt"),
        "a competing topology publish must fall back to invalidation"
    );
    cache.invalidate(&root, InvalidationCause::CreateRemoveRename);
    assert!(publish_from_basis("second-removed.txt"));
    assert!(
        flight.state.lock().result.is_none(),
        "a stale topology publish must leave the invalidation in place"
    );
}
